//! Native Effect-RPC-over-WebSocket engine compatible with `effect/unstable/rpc`
//! JSON serialization (`RpcSerialization.layerJson`).
//!
//! Supports both `/ws/bootstrap` (`bootstrap.negotiate`) and `/ws` (full RPC
//! methods + realtime streaming subscriptions).

use std::{
    collections::HashMap,
    sync::{Arc, atomic::Ordering},
};

use axum::{
    Json,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{sync::mpsc, task::JoinHandle};

use crate::{
    AppState, auth,
    http_native::{
        WS_PROTOCOL_EPOCH, WS_PROTOCOL_MAX_REVISION, WS_PROTOCOL_MIN_REVISION,
        WS_SERVER_CAPABILITIES, attach_dev_cors_headers,
    },
};

#[derive(Debug, Clone)]
pub struct RpcError {
    pub tag: Option<String>,
    pub message: String,
    pub code: Option<String>,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
}

impl RpcError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            tag: None,
            message: message.into(),
            code: None,
            retryable: false,
            retry_after_ms: None,
        }
    }

    pub fn with_code(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            tag: None,
            message: message.into(),
            code: Some(code.into()),
            retryable: false,
            retry_after_ms: None,
        }
    }

    pub fn with_tag(tag: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            tag: Some(tag.into()),
            message: message.into(),
            code: None,
            retryable: false,
            retry_after_ms: None,
        }
    }

    pub fn with_retry_after(mut self, retry_after_ms: u64) -> Self {
        self.retryable = true;
        self.retry_after_ms = Some(retry_after_ms);
        self
    }
}

pub enum RpcOutcome {
    Unary(Result<Value, RpcError>),
    Stream(JoinHandle<()>),
}

pub fn parse_query_pairs(query: Option<&str>) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    if let Some(q) = query {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            if let Some((raw_k, raw_v)) = pair.split_once('=') {
                pairs.push((
                    auth::percent_decode_query_component(raw_k),
                    auth::percent_decode_query_component(raw_v),
                ));
            } else {
                pairs.push((auth::percent_decode_query_component(pair), String::new()));
            }
        }
    }
    pairs
}

fn first_query_value<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn missing_required_capabilities(pairs: &[(String, String)]) -> Vec<String> {
    pairs
        .iter()
        .filter(|(k, _)| k == "x-saint-required-capability")
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty() && !WS_SERVER_CAPABILITIES.contains(&v.as_str()))
        .collect()
}

fn extract_client_scope(
    headers: &HeaderMap,
    pairs: &[(String, String)],
    session: Option<&auth::AuthenticatedSession>,
) -> Option<String> {
    if let Some(hdr) = headers
        .get("x-saint-client-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(hdr.to_string());
    }
    if let Some(q) = first_query_value(pairs, "x-saint-client-id")
        .or_else(|| first_query_value(pairs, "clientId"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(q.to_string());
    }
    session.map(|s| s.session_id.clone())
}

pub async fn handle_native_ws_bootstrap(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    state: Arc<AppState>,
) -> Response {
    if auth::should_reject_untrusted_origin(&headers, &state.config) {
        let mut resp =
            (StatusCode::FORBIDDEN, "Trusted request origin required.").into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }
    ws.on_upgrade(move |socket| serve_ws_loop(socket, state, true, None))
}

pub async fn handle_native_ws_feature(
    ws: WebSocketUpgrade,
    uri: Uri,
    headers: HeaderMap,
    state: Arc<AppState>,
) -> Response {
    let pairs = parse_query_pairs(uri.query());

    // 1. Protocol compatibility check (matches wsCompatibility.ts -> HTTP 426)
    let epoch = first_query_value(&pairs, "x-saint-protocol-epoch")
        .and_then(|v| v.parse::<i64>().ok());
    let revision = first_query_value(&pairs, "x-saint-protocol-revision")
        .and_then(|v| v.parse::<i64>().ok());
    let instance_id = first_query_value(&pairs, "x-saint-server-instance");

    if epoch != Some(WS_PROTOCOL_EPOCH)
        || revision.map_or(true, |r| {
            !(WS_PROTOCOL_MIN_REVISION..=WS_PROTOCOL_MAX_REVISION).contains(&r)
        })
        || instance_id != Some(state.config.server_instance_id.as_str())
    {
        let mut resp = (
            StatusCode::UPGRADE_REQUIRED,
            Json(json!({
                "_tag": "WsCompatibilityError",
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
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }

    let missing_caps = missing_required_capabilities(&pairs);
    if !missing_caps.is_empty() {
        let mut resp = (
            StatusCode::UPGRADE_REQUIRED,
            Json(json!({
                "_tag": "WsCompatibilityError",
                "code": "WS_CAPABILITY_MISSING",
                "message": format!("Server is missing required capabilities: {}", missing_caps.join(", ")),
                "action": "update-server",
                "retryable": false,
                "missingCapabilities": missing_caps,
                "serverBuild": state.config.server_build,
                "protocolEpoch": WS_PROTOCOL_EPOCH,
                "minRevision": WS_PROTOCOL_MIN_REVISION,
                "maxRevision": WS_PROTOCOL_MAX_REVISION,
            })),
        )
            .into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }

    // 2. Origin + Auth check (HTTP 403 / 401 before 101 Switching Protocols)
    let auth_session = match auth::authenticate_ws_upgrade(&state, &headers, uri.query()) {
        Ok(sess) => sess,
        Err((status, msg)) => {
            let mut resp = (status, Json(json!({ "error": msg }))).into_response();
            attach_dev_cors_headers(&mut resp, &headers);
            return resp;
        }
    };

    if let Some(ref sess) = auth_session {
        if let Some(db) = state.db.as_ref().and_then(|m| m.lock().ok()) {
            let _ = db.touch_auth_session_connected(&sess.session_id, &Utc::now().to_rfc3339());
        }
    }

    let client_scope = extract_client_scope(&headers, &pairs, auth_session.as_ref());
    ws.on_upgrade(move |socket| serve_ws_loop(socket, state, false, client_scope))
}

struct WsConnectionGuard {
    state: Arc<AppState>,
    client_scope: Option<String>,
    counted: bool,
}

impl Drop for WsConnectionGuard {
    fn drop(&mut self) {
        if self.counted {
            self.state.active_ws_connections.fetch_sub(1, Ordering::SeqCst);
            if let Ok(mut ts) = self.state.last_ws_activity_at.lock() {
                *ts = std::time::Instant::now();
            }
            self.state
                .gitlab_auth
                .note_client_disconnected(self.client_scope.as_deref());
        }
    }
}

async fn serve_ws_loop(
    socket: WebSocket,
    state: Arc<AppState>,
    bootstrap_only: bool,
    client_scope: Option<String>,
) {
    let _conn_guard = if !bootstrap_only {
        state.active_ws_connections.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut ts) = state.last_ws_activity_at.lock() {
            *ts = std::time::Instant::now();
        }
        state
            .gitlab_auth
            .note_client_connected(client_scope.as_deref());
        WsConnectionGuard {
            state: state.clone(),
            client_scope: client_scope.clone(),
            counted: true,
        }
    } else {
        WsConnectionGuard {
            state: state.clone(),
            client_scope: None,
            counted: false,
        }
    };

    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<String>(512);

    let writer_task = tokio::spawn(async move {
        while let Some(payload) = out_rx.recv().await {
            if ws_tx.send(Message::Text(payload.into())).await.is_err() {
                break;
            }
        }
    });

    let active_tasks: Arc<tokio::sync::Mutex<HashMap<String, JoinHandle<()>>>> =
        Arc::new(tokio::sync::Mutex::new(HashMap::new()));

    while let Some(Ok(msg)) = ws_rx.next().await {
        match msg {
            Message::Text(text) => {
                if let Ok(mut ts) = state.last_ws_activity_at.lock() {
                    *ts = std::time::Instant::now();
                }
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
                                if let Some(handle) = active_tasks.lock().await.remove(&req_id) {
                                    handle.abort();
                                }
                            }
                        }
                        "Request" => {
                            let req_id = frame.get("id").map(value_to_id).unwrap_or_default();
                            let method = frame
                                .get("tag")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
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
                                    .send(encode_exit_err(
                                        &req_id,
                                        &RpcError::new(
                                            "Only bootstrap.negotiate is available on /ws/bootstrap.",
                                        ),
                                    ))
                                    .await;
                                continue;
                            }

                            // Spawn every RPC concurrently so slow calls (usage fetches, git status,
                            // model discovery, etc.) never block Ping/Pong, Interrupt, or other RPCs.
                            let state_c = state.clone();
                            let out_tx_c = out_tx.clone();
                            let req_id_c = req_id.clone();
                            let scope_c = client_scope.clone();
                            let tasks_c = active_tasks.clone();
                            let handle = tokio::spawn(async move {
                                let outcome = crate::rpc::dispatch_with_scope(
                                    state_c,
                                    method,
                                    payload,
                                    req_id_c.clone(),
                                    out_tx_c.clone(),
                                    scope_c,
                                )
                                .await;
                                match outcome {
                                    RpcOutcome::Unary(Ok(val)) => {
                                        let _ = out_tx_c.send(encode_exit_ok(&req_id_c, val)).await;
                                        tasks_c.lock().await.remove(&req_id_c);
                                    }
                                    RpcOutcome::Unary(Err(err)) => {
                                        let _ = out_tx_c.send(encode_exit_err(&req_id_c, &err)).await;
                                        tasks_c.lock().await.remove(&req_id_c);
                                    }
                                    RpcOutcome::Stream(stream_handle) => {
                                        let mut guard = tasks_c.lock().await;
                                        if let Some(prev) = guard.insert(req_id_c.clone(), stream_handle) {
                                            // Keep stream handle registered; our wrapper task is finishing now.
                                            drop(prev);
                                        }
                                    }
                                }
                            });
                            active_tasks.lock().await.insert(req_id, handle);
                        }
                        _ => {}
                    }
                }
            }
            Message::Close(_) => break,
            Message::Ping(_) => {}
            _ => {}
        }
    }

    for (_, handle) in active_tasks.lock().await.drain() {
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
    let tag = err.tag.as_deref().unwrap_or("WsRpcError");
    error_obj.insert("_tag".into(), json!(tag));
    error_obj.insert("message".into(), json!(err.message));
    error_obj.insert(
        "cause".into(),
        json!({ "name": "Error", "message": err.message }),
    );
    if let Some(code) = &err.code {
        error_obj.insert("code".into(), json!(code));
    }
    error_obj.insert("retryable".into(), json!(err.retryable));
    if let Some(retry_after_ms) = err.retry_after_ms {
        error_obj.insert("retryAfterMs".into(), json!(retry_after_ms));
    }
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
