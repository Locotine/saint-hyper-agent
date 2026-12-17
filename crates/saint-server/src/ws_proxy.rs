//! Bidirectional WebSocket proxy forwarding `/ws` (and WS RPC traffic) to the
//! legacy Bun upstream while individual RPC methods are migrated to Rust.

use std::sync::Arc;

use axum::{
    Json,
    extract::{
        OriginalUri, State, WebSocketUpgrade,
        ws::{Message as AxumMessage, WebSocket},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::{connect_async, tungstenite::Message as TungMessage};

use crate::AppState;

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

pub async fn ws_proxy_handler(
    ws: WebSocketUpgrade,
    OriginalUri(uri): OriginalUri,
    State(state): State<Arc<AppState>>,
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

    ws.on_upgrade(move |client_socket| bridge_ws(client_socket, target_url))
}

async fn bridge_ws(client_socket: WebSocket, target_url: String) {
    let Ok((upstream_socket, _)) = connect_async(&target_url).await else {
        tracing::warn!(%target_url, "failed to connect to upstream websocket");
        return;
    };

    let (mut client_tx, mut client_rx) = client_socket.split();
    let (mut upstream_tx, mut upstream_rx) = upstream_socket.split();

    let client_to_upstream = async {
        while let Some(Ok(msg)) = client_rx.next().await {
            let mapped = match msg {
                AxumMessage::Text(t) => Some(TungMessage::Text(t.to_string().into())),
                AxumMessage::Binary(b) => Some(TungMessage::Binary(b)),
                AxumMessage::Ping(p) => Some(TungMessage::Ping(p)),
                AxumMessage::Pong(p) => Some(TungMessage::Pong(p)),
                AxumMessage::Close(_) => Some(TungMessage::Close(None)),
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
                TungMessage::Close(_) => Some(AxumMessage::Close(None)),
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
