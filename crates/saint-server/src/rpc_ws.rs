//! Native Effect-RPC-over-WebSocket engine compatible with `effect/unstable/rpc`
//! JSON serialization (`RpcSerialization.layerJson`).
//!
//! Supports both `/ws/bootstrap` (`bootstrap.negotiate`) and `/ws` (full RPC
//! methods + realtime streaming subscriptions).

use std::{
    collections::HashMap,
    sync::Arc,
};

use axum::{
    Json,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{sync::mpsc, task::JoinHandle};

use crate::{
    AppState, auth,
    http_native::{WS_PROTOCOL_EPOCH, WS_PROTOCOL_MAX_REVISION, WS_PROTOCOL_MIN_REVISION, WS_SERVER_CAPABILITIES},
};

#[derive(Debug, Clone)]
pub struct RpcError {
    pub message: String,
    pub code: Option<String>,
    pub retryable: bool,
}

impl RpcError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            retryable: false,
        }
    }

    pub fn with_code(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: Some(code.into()),
            retryable: false,
        }
    }
}

pub enum RpcOutcome {
    Unary(Result<Value, RpcError>),
    Stream(JoinHandle<()>),
}

fn parse_query_map(query: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                map.insert(k.to_string(), v.to_string());
            }
        }
    }
    map
}

pub async fn handle_native_ws_bootstrap(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    state: Arc<AppState>,
) -> Response {
    if auth::should_reject_untrusted_origin(&headers, &state.config) {
        return (StatusCode::FORBIDDEN, "Trusted request origin required.").into_response();
    }
    ws.on_upgrade(move |socket| serve_ws_loop(socket, state, true))
}

pub async fn handle_native_ws_feature(
    ws: WebSocketUpgrade,
    uri: Uri,
    headers: HeaderMap,
    state: Arc<AppState>,
) -> Response {
    let query = parse_query_map(uri.query());

    // 1. Protocol compatibility check (matches wsCompatibility.ts -> HTTP 426)
    let epoch = query
        .get("x-saint-protocol-epoch")
        .and_then(|v| v.parse::<i64>().ok());
    let revision = query
        .get("x-saint-protocol-revision")
        .and_then(|v| v.parse::<i64>().ok());
    let instance_id = query.get("x-saint-server-instance").map(String::as_str);

    if epoch != Some(WS_PROTOCOL_EPOCH)
        || revision.map_or(true, |r| !(WS_PROTOCOL_MIN_REVISION..=WS_PROTOCOL_MAX_REVISION).contains(&r))
        || instance_id != Some(state.config.server_instance_id.as_str())
    {
        return (
            StatusCode::UPGRADE_REQUIRED,
            Json(json!({
                "code": if instance_id.is_some() && instance_id != Some(state.config.server_instance_id.as_str()) {
                    "WS_SERVER_GENERATION_CHANGED"
                } else {
                    "WS_NEGOTIATION_REQUIRED"
                },
                "message": "Negotiate WebSocket compatibility via /ws/negotiate before connecting.",
                "action": "reload",
                "retryable": false,
                "serverBuild": state.config.server_build,
                "protocolEpoch": WS_PROTOCOL_EPOCH,
                "minRevision": WS_PROTOCOL_MIN_REVISION,
                "maxRevision": WS_PROTOCOL_MAX_REVISION,
            })),
        )
            .into_response();
    }

    // 2. Origin + Auth check (HTTP 403 / 401 before 101 Switching Protocols)
    if let Err((status, msg)) = auth::authenticate_ws_upgrade(&state, &headers, uri.query()) {
        return (status, Json(json!({ "error": msg }))).into_response();
    }

    ws.on_upgrade(move |socket| serve_ws_loop(socket, state, false))
}

async fn serve_ws_loop(socket: WebSocket, state: Arc<AppState>, bootstrap_only: bool) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<String>(256);

    let writer_task = tokio::spawn(async move {
        while let Some(payload) = out_rx.recv().await {
            if ws_tx.send(Message::Text(payload.into())).await.is_err() {
                break;
            }
        }
    });

    let mut active_streams: HashMap<String, JoinHandle<()>> = HashMap::new();

    while let Some(Ok(msg)) = ws_rx.next().await {
        match msg {
            Message::Text(text) => {
                let Ok(parsed) = serde_json::from_str::<Value>(text.as_str()) else {
                    continue;
                };
                let frames: Vec<Value> = match parsed {
                    Value::Array(arr) => arr,
                    other => vec![other],
                };
                for frame in frames {
                    let tag = frame.get("_tag").and_then(Value::as_str).unwrap_or("");
                    match tag {
                        "Ping" => {
                            let _ = out_tx.send(json!({ "_tag": "Pong" }).to_string()).await;
                        }
                        "Interrupt" => {
                            if let Some(req_id) = frame.get("requestId").map(value_to_id) {
                                if let Some(handle) = active_streams.remove(&req_id) {
                                    handle.abort();
                                }
                            }
                        }
                        "Request" => {
                            let req_id = frame.get("id").map(value_to_id).unwrap_or_default();
                            let method = frame.get("tag").and_then(Value::as_str).unwrap_or("").to_string();
                            let payload = frame.get("payload").cloned().unwrap_or_else(|| json!({}));
                            tracing::debug!(%req_id, %method, "ws rpc request");

                            if method == "bootstrap.negotiate" {
                                let res = json!({
                                    "protocolEpoch": WS_PROTOCOL_EPOCH,
                                    "negotiatedRevision": WS_PROTOCOL_MAX_REVISION,
                                    "serverBuild": state.config.server_build,
                                    "serverInstanceId": state.config.server_instance_id,
                                    "capabilities": WS_SERVER_CAPABILITIES,
                                });
                                let _ = out_tx.send(encode_exit_ok(&req_id, res)).await;
                                continue;
                            }
                            if bootstrap_only {
                                let _ = out_tx
                                    .send(encode_exit_err(&req_id, &RpcError::new("Only bootstrap.negotiate is available on /ws/bootstrap.")))
                                    .await;
                                continue;
                            }

                            let outcome = crate::rpc::dispatch(
                                state.clone(),
                                method,
                                payload,
                                req_id.clone(),
                                out_tx.clone(),
                            )
                            .await;
                            match outcome {
                                RpcOutcome::Unary(Ok(val)) => {
                                    let _ = out_tx.send(encode_exit_ok(&req_id, val)).await;
                                }
                                RpcOutcome::Unary(Err(err)) => {
                                    let _ = out_tx.send(encode_exit_err(&req_id, &err)).await;
                                }
                                RpcOutcome::Stream(handle) => {
                                    active_streams.insert(req_id, handle);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Message::Close(_) => break,
            Message::Ping(data) => {
                // Axum handles pong automatically in most cases; ignore binary ping frames.
                let _ = data;
            }
            _ => {}
        }
    }

    for (_, handle) in active_streams.drain() {
        handle.abort();
    }
    drop(out_tx);
    writer_task.abort();
}

fn value_to_id(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => v.to_string(),
    }
}

pub fn encode_exit_ok(request_id: &str, value: Value) -> String {
    json!({
        "_tag": "Exit",
        "requestId": request_id,
        "exit": {
            "_tag": "Success",
            "value": value,
        }
    })
    .to_string()
}

pub fn encode_exit_err(request_id: &str, err: &RpcError) -> String {
    let mut error_obj = serde_json::Map::new();
    error_obj.insert("_tag".into(), json!("WsRpcError"));
    error_obj.insert("message".into(), json!(err.message));
    error_obj.insert(
        "cause".into(),
        json!({ "name": "Error", "message": err.message }),
    );
    if let Some(code) = &err.code {
        error_obj.insert("code".into(), json!(code));
    }
    error_obj.insert("retryable".into(), json!(err.retryable));
    json!({
        "_tag": "Exit",
        "requestId": request_id,
        "exit": {
            "_tag": "Failure",
            "cause": [{
                "_tag": "Fail",
                "error": Value::Object(error_obj),
            }]
        }
    })
    .to_string()
}

pub fn encode_chunk(request_id: &str, value: Value) -> String {
    json!({
        "_tag": "Chunk",
        "requestId": request_id,
        "values": [value],
    })
    .to_string()
}
