//! Bidirectional WebSocket proxy forwarding ANY WebSocket upgrade path (`/`,
//! `/ws`, `/ws/bootstrap`, `/ws/feature`, binary streams, etc.) to the upstream
//! server while preserving Auth, Cookie, Origin, Sec-WebSocket-Protocol, AND
//! upstream handshake rejection HTTP status codes (e.g. 401, 403, 426).

use std::sync::Arc;

use axum::{
    Json,
    body::Body,
    extract::ws::{CloseFrame as AxumCloseFrame, Message as AxumMessage, WebSocket, WebSocketUpgrade},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{
        Error as TungError, Message as TungMessage,
        client::IntoClientRequest,
        protocol::{CloseFrame as TungCloseFrame, frame::coding::CloseCode},
    },
};

use crate::AppState;

const FORWARDED_WS_HEADERS: &[&str] = &[
    "cookie",
    "authorization",
    "origin",
    "sec-websocket-protocol",
    "user-agent",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-saint-client-id",
    "x-saint-auth-token",
];

pub fn http_to_ws_url(upstream_http: &str, path_and_query: &str) -> String {
    let base = if let Some(rest) = upstream_http.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = upstream_http.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        upstream_http.to_string()
    };
    format!("{}{}", base.trim_end_matches('/'), path_and_query)
}

pub fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get("upgrade")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
}

pub async fn handle_ws_upgrade(
    ws: WebSocketUpgrade,
    uri: Uri,
    headers: HeaderMap,
    state: Arc<AppState>,
) -> Response {
    let Some(upstream) = state.upstream_url.clone() else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(serde_json::json!({
                "error": "ws_upstream_not_configured",
                "message": "WebSocket proxy requires SAINT_RUST_UPSTREAM_URL during Strangler Fig migration."
            })),
        )
            .into_response();
    };
    let pq = uri
        .path_and_query()
        .map(|v| v.as_str().to_string())
        .unwrap_or_else(|| "/ws".to_string());
    let target_url = http_to_ws_url(&upstream, &pq);

    let mut request = match target_url.clone().into_client_request() {
        Ok(req) => req,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("Invalid upstream websocket URL: {err}"),
            )
                .into_response();
        }
    };

    // Preserve client Host header so upstream same-origin checks (Origin vs Host)
    // match the public front-door address browsers connect to.
    if let Some(host_hdr) = headers.get("host") {
        if let Ok(hv) = HeaderValue::from_bytes(host_hdr.as_bytes()) {
            request
                .headers_mut()
                .insert(axum::http::header::HOST, hv.clone());
            if !headers.contains_key("x-forwarded-host") {
                request
                    .headers_mut()
                    .insert(HeaderName::from_static("x-forwarded-host"), hv);
            }
        }
    }

    for (name, value) in &headers {
        let lower = name.as_str().to_ascii_lowercase();
        if FORWARDED_WS_HEADERS.contains(&lower.as_str()) {
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(lower.as_bytes()),
                HeaderValue::from_bytes(value.as_bytes()),
            ) {
                request.headers_mut().append(hn, hv);
            }
        }
    }

    // Connect to upstream BEFORE upgrading the client socket so HTTP 401/403/426
    // rejections propagate verbatim to Saint's WS compatibility / auth handler.
    let (upstream_socket, upstream_resp) = match connect_async(request).await {
        Ok(pair) => pair,
        Err(TungError::Http(err_resp)) => {
            let status = StatusCode::from_u16(err_resp.status().as_u16())
                .unwrap_or(StatusCode::BAD_GATEWAY);
            let mut builder = Response::builder().status(status);
            for (name, value) in err_resp.headers() {
                if name.as_str().eq_ignore_ascii_case("connection")
                    || name.as_str().eq_ignore_ascii_case("upgrade")
                    || name.as_str().eq_ignore_ascii_case("transfer-encoding")
                {
                    continue;
                }
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(name.as_str().as_bytes()),
                    HeaderValue::from_bytes(value.as_bytes()),
                ) {
                    builder = builder.header(hn, hv);
                }
            }
            let body = err_resp.into_body().unwrap_or_default();
            return builder
                .body(Body::from(body))
                .unwrap_or_else(|_| status.into_response());
        }
        Err(err) => {
            tracing::warn!(%target_url, %err, "failed to connect to upstream websocket");
            return (
                StatusCode::BAD_GATEWAY,
                format!("Upstream WebSocket unreachable: {err}"),
            )
                .into_response();
        }
    };

    let ws = if let Some(selected_proto) = upstream_resp
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
    {
        ws.protocols([selected_proto.to_string()])
    } else {
        ws
    };

    ws.on_upgrade(move |client_socket| bridge_ws(client_socket, upstream_socket))
}

async fn bridge_ws(
    client_socket: WebSocket,
    upstream_socket: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
) {
    let (mut client_tx, mut client_rx) = client_socket.split();
    let (mut upstream_tx, mut upstream_rx) = upstream_socket.split();

    let client_to_upstream = async {
        while let Some(Ok(msg)) = client_rx.next().await {
            let mapped = match msg {
                AxumMessage::Text(t) => Some(TungMessage::Text(t.to_string().into())),
                AxumMessage::Binary(b) => Some(TungMessage::Binary(b)),
                AxumMessage::Ping(p) => Some(TungMessage::Ping(p)),
                AxumMessage::Pong(p) => Some(TungMessage::Pong(p)),
                AxumMessage::Close(frame) => {
                    let close = frame.map(|f| TungCloseFrame {
                        code: CloseCode::from(f.code),
                        reason: f.reason.to_string().into(),
                    });
                    Some(TungMessage::Close(close))
                }
            };
            if let Some(out) = mapped {
                if upstream_tx.send(out).await.is_err() {
                    break;
                }
            }
        }
    };

    let upstream_to_client = async {
        while let Some(Ok(msg)) = upstream_rx.next().await {
            let mapped = match msg {
                TungMessage::Text(t) => Some(AxumMessage::Text(t.to_string().into())),
                TungMessage::Binary(b) => Some(AxumMessage::Binary(b)),
                TungMessage::Ping(p) => Some(AxumMessage::Ping(p)),
                TungMessage::Pong(p) => Some(AxumMessage::Pong(p)),
                TungMessage::Close(frame) => {
                    let close = frame.map(|f| AxumCloseFrame {
                        code: u16::from(f.code),
                        reason: f.reason.to_string().into(),
                    });
                    Some(AxumMessage::Close(close))
                }
                TungMessage::Frame(_) => None,
            };
            if let Some(out) = mapped {
                if client_tx.send(out).await.is_err() {
                    break;
                }
            }
        }
    };

    tokio::select! {
        _ = client_to_upstream => {}
        _ = upstream_to_client => {}
    }
}
