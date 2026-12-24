//! Native Effect-RPC-over-WebSocket engine compatible with `effect/unstable/rpc`
//! JSON serialization (`RpcSerialization.layerJson`).
//!
//! Supports both `/ws/bootstrap` (`bootstrap.negotiate`) and `/ws` (full RPC
//! methods + realtime streaming subscriptions).

use std::{
    collections::HashMap,
    sync::{atomic::Ordering, Arc},
};

use axum::{
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json,
};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{sync::mpsc, task::JoinHandle};

use crate::{
    auth,
    http_native::{
        attach_dev_cors_headers, WS_PROTOCOL_EPOCH, WS_PROTOCOL_MAX_REVISION,
        WS_PROTOCOL_MIN_REVISION, WS_SERVER_CAPABILITIES,
    },
    AppState,
};

#[derive(Debug, Clone)]
pub struct RpcError {
    pub tag: Option<String>,
    pub message: String,
    pub code: Option<String>,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    pub extra_fields: Option<Box<serde_json::Map<String, Value>>>,
}

impl RpcError {
    pub fn exception(name: &str, message: impl Into<String>) -> Self {
        let message = message.into();
        let cause = json!({ "name": name, "message": message });
        Self::new(message).with_extra_field("cause", cause)
    }

    pub fn new(message: impl Into<String>) -> Self {
        Self {
            tag: None,
            message: message.into(),
            code: None,
            retryable: false,
            retry_after_ms: None,
            extra_fields: None,
        }
    }

    pub fn with_code(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            tag: None,
            message: message.into(),
            code: Some(code.into()),
            retryable: false,
            retry_after_ms: None,
            extra_fields: None,
        }
    }

    pub fn with_tag(tag: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            tag: Some(tag.into()),
            message: message.into(),
            code: None,
            retryable: false,
            retry_after_ms: None,
            extra_fields: None,
        }
    }

    pub fn with_retry_after(mut self, retry_after_ms: u64) -> Self {
        self.retryable = true;
        self.retry_after_ms = Some(retry_after_ms);
        self
    }

    pub fn with_extra_field(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extra_fields
            .get_or_insert_with(|| Box::new(serde_json::Map::new()))
            .insert(key.into(), value);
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

pub(crate) fn is_valid_remote_client_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() < 10 || bytes.len() > 50 {
        return false;
    }
    let Some(dash_pos) = raw.rfind('-') else {
        return false;
    };
    let (prefix, suffix) = (&raw[..dash_pos], &raw[dash_pos + 1..]);
    if prefix.is_empty() || prefix.len() > 41 || suffix.len() != 8 {
        return false;
    }
    let first = prefix.as_bytes()[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    prefix
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        && suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn extract_client_scope(
    headers: &HeaderMap,
    pairs: &[(String, String)],
    session: Option<&auth::AuthenticatedSession>,
) -> Option<String> {
    if let Some(q) = first_query_value(pairs, "client")
        .or_else(|| first_query_value(pairs, "x-saint-client-id"))
        .or_else(|| first_query_value(pairs, "clientId"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(q.to_string());
    }
    if let Some(hdr) = headers
        .get("x-saint-client-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(hdr.to_string());
    }
    session.map(|s| s.session_id.clone())
}

pub async fn handle_native_ws_bootstrap(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    state: Arc<AppState>,
) -> Response {
    if auth::should_reject_untrusted_origin(&headers, &state.config) {
        let mut resp = (StatusCode::FORBIDDEN, "Trusted request origin required.").into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }
    ws.on_upgrade(move |socket| serve_ws_loop(socket, state, true, None, None, false))
}

pub async fn handle_native_ws_feature(
    ws: WebSocketUpgrade,
    uri: Uri,
    headers: HeaderMap,
    state: Arc<AppState>,
) -> Response {
    let pairs = parse_query_pairs(uri.query());

    // 1. Origin + Auth check first (HTTP 403 / 401 before protocol negotiation)
    if auth::should_reject_untrusted_origin(&headers, &state.config) {
        let mut resp = (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Trusted request origin required." })),
        )
            .into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }

    // 2. Protocol compatibility check (matches wsCompatibility.ts -> HTTP 426)
    let epoch =
        first_query_value(&pairs, "x-saint-protocol-epoch").and_then(|v| v.parse::<i64>().ok());
    let revision =
        first_query_value(&pairs, "x-saint-protocol-revision").and_then(|v| v.parse::<i64>().ok());
    let instance_id = first_query_value(&pairs, "x-saint-server-instance");

    if epoch != Some(WS_PROTOCOL_EPOCH)
        || revision.map_or(true, |r| {
            !(WS_PROTOCOL_MIN_REVISION..=WS_PROTOCOL_MAX_REVISION).contains(&r)
        })
        || instance_id != Some(state.config.server_instance_id.as_str())
    {
        let (code, action) = if instance_id.is_some()
            && instance_id != Some(state.config.server_instance_id.as_str())
        {
            ("WS_SERVER_GENERATION_CHANGED", "reload")
        } else if let Some(e) = epoch.filter(|e| *e != WS_PROTOCOL_EPOCH) {
            (
                "WS_PROTOCOL_INCOMPATIBLE",
                if e > WS_PROTOCOL_EPOCH {
                    "update-server"
                } else {
                    "update-client"
                },
            )
        } else if let Some(r) =
            revision.filter(|r| !(WS_PROTOCOL_MIN_REVISION..=WS_PROTOCOL_MAX_REVISION).contains(r))
        {
            (
                "WS_PROTOCOL_INCOMPATIBLE",
                if r > WS_PROTOCOL_MAX_REVISION {
                    "update-server"
                } else {
                    "update-client"
                },
            )
        } else {
            ("WS_NEGOTIATION_REQUIRED", "reload")
        };
        let mut resp = (
            StatusCode::UPGRADE_REQUIRED,
            Json(json!({
                "_tag": "WsCompatibilityError",
                "code": code,
                "message": "Negotiate WebSocket compatibility via /ws/negotiate before connecting.",
                "action": action,
                "retryable": false,
                "serverBuild": state.config.server_build,
                "protocolEpoch": WS_PROTOCOL_EPOCH,
                "minRevision": WS_PROTOCOL_MIN_REVISION,
                "maxRevision": WS_PROTOCOL_MAX_REVISION,
            })),
        )
            .into_response();
        resp.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }

    let missing_caps = missing_required_capabilities(&pairs);
    if !missing_caps.is_empty() {
        let mut resp = (
            StatusCode::UPGRADE_REQUIRED,
            Json(json!({
                "_tag": "WsCompatibilityError",
                "code": "WS_CAPABILITIES_INCOMPATIBLE",
                "message": format!("Server is missing required capabilities: {}", missing_caps.join(", ")),
                "action": "update-server",
                "retryable": false,
                "serverBuild": state.config.server_build,
                "protocolEpoch": WS_PROTOCOL_EPOCH,
                "minRevision": WS_PROTOCOL_MIN_REVISION,
                "maxRevision": WS_PROTOCOL_MAX_REVISION,
            })),
        )
            .into_response();
        resp.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }

    // 3. Auth check (HTTP 401 before 101 Switching Protocols)
    let auth_session = match auth::authenticate_ws_upgrade(&state, &headers, uri.query()) {
        Ok(sess) => sess,
        Err((status, msg)) => {
            let mut resp = (status, Json(json!({ "error": msg }))).into_response();
            attach_dev_cors_headers(&mut resp, &headers);
            return resp;
        }
    };

    if state.config.client_scoped {
        let client_param = first_query_value(&pairs, "client").map(str::trim);
        if !client_param.is_some_and(is_valid_remote_client_id) {
            let mut resp = (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "This server needs a client id." })),
            )
                .into_response();
            attach_dev_cors_headers(&mut resp, &headers);
            return resp;
        }
    }

    let session_registration = if let Some(ref sess) = auth_session {
        if let Some(db) = state.db.as_ref().and_then(|m| m.lock().ok()) {
            let _ = db.touch_auth_session_connected(
                &sess.session_id,
                &Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            );
        }
        match state.auth.register_ws_session(&sess.session_id) {
            Some((conn_id, close_rx)) => Some((sess.session_id.clone(), conn_id, close_rx)),
            None => {
                let mut resp = (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({ "error": "Too many concurrent WebSocket connections for this session." })),
                )
                    .into_response();
                attach_dev_cors_headers(&mut resp, &headers);
                return resp;
            }
        }
    } else {
        None
    };

    let can_observe = auth_session
        .as_ref()
        .map_or_else(|| !state.config.requires_auth(), |s| s.role == "owner");
    let client_scope = extract_client_scope(&headers, &pairs, auth_session.as_ref());
    ws.on_upgrade(move |socket| {
        serve_ws_loop(
            socket,
            state,
            false,
            client_scope,
            session_registration,
            can_observe,
        )
    })
}

struct WsConnectionGuard {
    state: Arc<AppState>,
    client_scope: Option<String>,
    session_key: Option<(String, u64)>,
    counted: bool,
}

impl Drop for WsConnectionGuard {
    fn drop(&mut self) {
        if let Some((ref sid, conn_id)) = self.session_key {
            self.state.auth.unregister_ws_session(sid, conn_id);
        }
        if self.counted {
            self.state
                .active_ws_connections
                .fetch_sub(1, Ordering::SeqCst);
            if let Ok(mut ts) = self.state.last_ws_activity_at.lock() {
                *ts = std::time::Instant::now();
            }
            self.state
                .gitlab_auth
                .note_client_disconnected(self.client_scope.as_deref());
            if let Some(ref cid) = self.client_scope {
                let st = self.state.clone();
                let cid_owned = cid.clone();
                tokio::spawn(async move {
                    let mut ui = st.ui_sync_state.lock().await;
                    if ui.presence.remove(&cid_owned).is_some() {
                        let presence_list: Vec<Value> = ui.presence.values().cloned().collect();
                        let _ = st.events.ui_sync.send(json!({
                            "type": "presenceUpdated",
                            "presences": presence_list,
                        }));
                    }
                });
            }
        }
    }
}

async fn serve_ws_loop(
    socket: WebSocket,
    state: Arc<AppState>,
    bootstrap_only: bool,
    client_scope: Option<String>,
    session_registration: Option<(String, u64, tokio::sync::oneshot::Receiver<()>)>,
    can_observe: bool,
) {
    let (session_key, mut revoke_rx) = match session_registration {
        Some((sid, cid, rx)) => (Some((sid, cid)), Some(rx)),
        None => (None, None),
    };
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
            session_key,
            counted: true,
        }
    } else {
        WsConnectionGuard {
            state: state.clone(),
            client_scope: None,
            session_key,
            counted: false,
        }
    };

    let (mut ws_tx, mut ws_rx) = socket.split();
    // Keep debugger ownership connection-local, including for two owner sockets.
    let mut debug_state = None;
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

    // Requests run side by side, except those of one lane (`ordered_lane`).
    let mut lanes: HashMap<String, tokio::sync::oneshot::Receiver<()>> = HashMap::new();

    loop {
        let next_msg = if let Some(ref mut rrx) = revoke_rx {
            tokio::select! {
                _ = rrx => break,
                m = ws_rx.next() => m,
            }
        } else {
            ws_rx.next().await
        };
        let Some(Ok(msg)) = next_msg else {
            break;
        };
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
                            let payload =
                                frame.get("payload").cloned().unwrap_or_else(|| json!({}));
                            tracing::debug!(%req_id, %method, "ws rpc request");

                            if method == "bootstrap.negotiate" {
                                let req_epoch =
                                    payload.get("protocolEpoch").and_then(Value::as_i64);
                                let req_min = payload.get("minRevision").and_then(Value::as_i64);
                                let req_max = payload.get("maxRevision").and_then(Value::as_i64);
                                let req_caps: Vec<String> = payload
                                    .get("requiredCapabilities")
                                    .and_then(Value::as_array)
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(Value::as_str)
                                            .filter(|c| !WS_SERVER_CAPABILITIES.contains(c))
                                            .map(ToString::to_string)
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                if let (Some(e), Some(lo), Some(hi)) = (req_epoch, req_min, req_max)
                                {
                                    if lo > hi
                                        || e != WS_PROTOCOL_EPOCH
                                        || hi < WS_PROTOCOL_MIN_REVISION
                                        || lo > WS_PROTOCOL_MAX_REVISION
                                    {
                                        let err = RpcError::with_tag(
                                            "WsCompatibilityError",
                                            "Client and server WebSocket protocol versions are incompatible.",
                                        )
                                        .with_extra_field("code", json!("WS_PROTOCOL_INCOMPATIBLE"))
                                        .with_extra_field(
                                            "action",
                                            json!(if lo > hi {
                                                "reload"
                                            } else if e > WS_PROTOCOL_EPOCH || lo > WS_PROTOCOL_MAX_REVISION {
                                                "update-server"
                                            } else {
                                                "update-client"
                                            }),
                                        )
                                        .with_extra_field("serverBuild", json!(state.config.server_build))
                                        .with_extra_field("protocolEpoch", json!(WS_PROTOCOL_EPOCH))
                                        .with_extra_field("minRevision", json!(WS_PROTOCOL_MIN_REVISION))
                                        .with_extra_field("maxRevision", json!(WS_PROTOCOL_MAX_REVISION));
                                        let _ = out_tx.send(encode_exit_err(&req_id, &err)).await;
                                        continue;
                                    }
                                }
                                if !req_caps.is_empty() {
                                    let err = RpcError::with_tag(
                                        "WsCompatibilityError",
                                        format!(
                                            "Server is missing required capabilities: {}",
                                            req_caps.join(", ")
                                        ),
                                    )
                                    .with_extra_field("code", json!("WS_CAPABILITIES_INCOMPATIBLE"))
                                    .with_extra_field("action", json!("update-server"))
                                    .with_extra_field(
                                        "serverBuild",
                                        json!(state.config.server_build),
                                    )
                                    .with_extra_field("protocolEpoch", json!(WS_PROTOCOL_EPOCH))
                                    .with_extra_field(
                                        "minRevision",
                                        json!(WS_PROTOCOL_MIN_REVISION),
                                    )
                                    .with_extra_field(
                                        "maxRevision",
                                        json!(WS_PROTOCOL_MAX_REVISION),
                                    );
                                    let _ = out_tx.send(encode_exit_err(&req_id, &err)).await;
                                    continue;
                                }
                                let negotiated = req_max
                                    .map(|hi| hi.min(WS_PROTOCOL_MAX_REVISION))
                                    .unwrap_or(WS_PROTOCOL_MAX_REVISION);
                                let res = json!({
                                    "protocolEpoch": WS_PROTOCOL_EPOCH,
                                    "negotiatedRevision": negotiated,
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

                            if !can_observe
                                && matches!(
                                    method.as_str(),
                                    "computer.getState"
                                        | "computer.getAuditHistory"
                                        | "computer.getThreadState"
                                        | "computer.setControlEnabled"
                                        | "computer.getScreenSize"
                                        | "computer.listWindows"
                                        | "device.list" | "device.describeUi" | "device.screenshot"
                                        | "server.listExternalMcpIntegrations" | "server.createExternalMcpIntegration"
                                        | "server.refreshExternalMcpPairing" | "server.revokeExternalMcpIntegration"
                                        | "server.listMcpConnectors" | "server.getMcpConnectorSetup"
                                        | "server.connectMcpConnector" | "server.disconnectMcpConnector"
                                )
                            {
                                let error = RpcError::with_code(
                                    "This operation requires owner access.",
                                    "FORBIDDEN",
                                );
                                let _ = out_tx.send(encode_exit_err(&req_id, &error)).await;
                                continue;
                            }

                            // Register task handle BEFORE letting it remove itself to avoid active_tasks leak.
                            let state_c = if method.starts_with("editor.debug.") {
                                debug_state.get_or_insert_with(|| {
                                    let mut local = (*state).clone();
                                    local.editor_debug = crate::rpc::editor_debug::EditorDebugRuntime::new();
                                    Arc::new(local)
                                }).clone()
                            } else {
                                state.clone()
                            };
                            let out_tx_c = out_tx.clone();
                            let req_id_c = req_id.clone();
                            let scope_c = client_scope.clone();
                            let tasks_c = active_tasks.clone();
                            let turn = ordered_lane(&method, &payload).map(|lane| {
                                lanes.retain(|_, done| {
                                    done.try_recv()
                                        == Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                                });
                                let (done, wait) = tokio::sync::oneshot::channel();
                                (lanes.insert(lane, wait), done)
                            });
                            let mut tasks_guard = active_tasks.lock().await;
                            let handle = tokio::spawn(async move {
                                // Dropped when this request is done, which lets the next one go.
                                let _done = match turn {
                                    Some((before, done)) => {
                                        if let Some(before) = before {
                                            if method == "terminal.write" {
                                                let _ = before.await;
                                            } else {
                                                // One stuck command must not disable Stop.
                                                let _ =
                                                    tokio::time::timeout(LANE_WAIT, before).await;
                                            }
                                        }
                                        Some(done)
                                    }
                                    None => None,
                                };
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
                                        let _ =
                                            out_tx_c.send(encode_exit_err(&req_id_c, &err)).await;
                                        tasks_c.lock().await.remove(&req_id_c);
                                    }
                                    RpcOutcome::Stream(stream_handle) => {
                                        let mut guard = tasks_c.lock().await;
                                        guard.insert(req_id_c.clone(), stream_handle);
                                    }
                                }
                            });
                            tasks_guard.insert(req_id, handle);
                            drop(tasks_guard);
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

/// How long a command waits for the one before it on the same thread.
const LANE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Requests with the same lane are handled in the order they were sent: what is typed into a
/// terminal, and the commands of a thread (a Stop must not overtake the message before it).
fn ordered_lane(method: &str, payload: &Value) -> Option<String> {
    match method {
        "terminal.write" => {
            Some(json!([payload["threadId"], payload["terminalId"]]).to_string())
        }
        "orchestration.dispatchCommand" => payload["threadId"].as_str().map(ToString::to_string),
        _ => None,
    }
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

#[test]
fn ws_error_only_includes_supplied_retry_metadata_for_plain_errors() {
    let error = |err: RpcError| {
        let frame: Value = serde_json::from_str(&encode_exit_err("one", &err)).unwrap();
        frame["exit"]["cause"][0]["error"].clone()
    };
    assert_eq!(
        error(RpcError::new("Invalid URL")),
        json!({"_tag":"WsRpcError","message":"Invalid URL"})
    );
    let retry = error(RpcError::new("Busy").with_retry_after(500));
    assert_eq!(retry["retryable"], true);
    assert_eq!(retry["retryAfterMs"], 500);
}

pub fn encode_exit_err(request_id: &str, err: &RpcError) -> String {
    let mut error_obj = serde_json::Map::new();
    let tag = err.tag.as_deref().unwrap_or("WsRpcError");
    error_obj.insert("_tag".into(), json!(tag));
    error_obj.insert("message".into(), json!(err.message));
    if err.code.is_some() || err.retryable {
        error_obj.insert("retryable".into(), json!(err.retryable));
    }
    if let Some(code) = &err.code {
        error_obj.insert("code".into(), json!(code));
    }
    if let Some(retry_after_ms) = err.retry_after_ms {
        error_obj.insert("retryAfterMs".into(), json!(retry_after_ms));
    }
    if let Some(extra) = &err.extra_fields {
        for (k, v) in extra.as_ref() {
            error_obj.insert(k.clone(), v.clone());
        }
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

#[test]
fn commands_of_one_thread_and_typing_in_one_terminal_share_a_lane() {
    let command = |kind: &str, thread: &str| {
        ordered_lane("orchestration.dispatchCommand", &json!({ "type": kind, "threadId": thread }))
    };
    let start = command("thread.turn.start", "a");
    assert!(start.is_some());
    assert_eq!(start, command("thread.turn.interrupt", "a"));
    assert_ne!(start, command("thread.turn.interrupt", "b"));
    let write = json!({ "threadId": "a", "terminalId": "1", "data": "x" });
    assert!(ordered_lane("terminal.write", &write).is_some_and(|lane| Some(lane) != start));
    assert_eq!(ordered_lane("orchestration.getSnapshot", &json!({ "threadId": "a" })), None);
}
