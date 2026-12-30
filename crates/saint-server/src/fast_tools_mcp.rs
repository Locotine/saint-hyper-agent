//! In-process MCP Streamable HTTP endpoint serving the agent gateway tools, the fast file
//! tools among them (`agent_gateway::fast_file_tools`), to local and remote provider CLIs
//! (TypeScript `agentGateway/httpRoute.ts`, `mcpTransport.ts` and `protocol.ts`).
//!
//! Every POST gets one JSON response, so no session or stream state is kept here. A body may
//! be a JSON-RPC batch; its requests run concurrently, and `notifications/cancelled` (in the
//! same batch or a later POST) aborts a running request, as does the end of the turn that
//! minted the token.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use tokio::task::AbortHandle;

use crate::agent_gateway::code_mode::{is_code_mode_tool, CodeMode};
use crate::AppState;

const MCP_DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
const MCP_SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const MCP_MAX_BODY_BYTES: usize = 1024 * 1024;
pub(crate) const MCP_MAX_BATCH_MESSAGES: usize = 50;
const JSON_RPC_PARSE_ERROR: i64 = -32700;
pub(crate) const JSON_RPC_INVALID_REQUEST: i64 = -32600;
pub(crate) const JSON_RPC_METHOD_NOT_FOUND: i64 = -32601;
pub(crate) const JSON_RPC_INVALID_PARAMS: i64 = -32602;
/// TypeScript `AGENT_GATEWAY_INSTRUCTIONS`, shortened: the policy holds the rules.
const MCP_INSTRUCTIONS: &str =
    "Saint tools are thread-scoped; the host's Saint harness policy has the full rules. Use browser_* only for Saint's in-app browser.";

/// Some models heed the server's instructions more than the policy, so the one file rule they
/// break stands here too, in short.
const MCP_FILE_REMINDER: &str =
    "Workspace files: use saint_code_search, saint_code_read, saint_patch_*, saint_write_file, and saint_run_check instead of your built-in tools and shell, from the first call.";

fn instructions(writable: bool) -> String {
    if !writable {
        return MCP_INSTRUCTIONS.to_string();
    }
    format!("{MCP_INSTRUCTIONS}\n{MCP_FILE_REMINDER}")
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

/// TypeScript `extractBearerToken`: `Bearer <token>`, scheme case-insensitive.
pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .trim();
    let scheme = raw.get(..6)?;
    let rest = &raw[6..];
    if !scheme.eq_ignore_ascii_case("bearer") || !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(rest.trim()).filter(|token| !token.is_empty())
}

pub(crate) fn authorize_request(headers: &HeaderMap, expected_token: &str) -> bool {
    bearer_token(headers)
        .is_some_and(|token| constant_time_eq(expected_token.as_bytes(), token.as_bytes()))
}

pub(crate) type Grants = Arc<std::sync::Mutex<HashMap<String, Grant>>>;
#[derive(Clone)]
pub(crate) struct Grant {
    pub writable: bool,
    pub connectors: Vec<(String, String)>,
    /// `(server name, connector id)` of every connector connected when the token was minted;
    /// Code Mode reaches them, read-only unless the session has full access.
    pub code_mode_connectors: Vec<(String, String)>,
    /// The desktop that owns the thread, on a host that serves several; its connectors apply.
    pub desktop: Option<Arc<str>>,
    /// The provider turn this token was minted for; agent gateway tools act as it.
    pub caller: Option<crate::agent_gateway::GatewayCaller>,
    /// The provider whose session the token was minted for.
    pub provider: Option<String>,
}

/// Running requests by token, so a cancellation or the end of the turn can abort them
/// (TypeScript `inFlightRequestRegistry.ts`).
struct InFlight {
    request_key: String,
    sequence: u64,
    abort: AbortHandle,
}
static IN_FLIGHT: LazyLock<Mutex<HashMap<String, Vec<InFlight>>>> = LazyLock::new(Default::default);
static IN_FLIGHT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn register_in_flight(token: &str, request_key: String, abort: AbortHandle) -> u64 {
    let sequence = IN_FLIGHT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut map) = IN_FLIGHT.lock() {
        map.entry(token.to_string()).or_default().push(InFlight {
            request_key,
            sequence,
            abort,
        });
    }
    sequence
}

fn unregister_in_flight(token: &str, sequence: u64) {
    if let Ok(mut map) = IN_FLIGHT.lock() {
        if let Some(entries) = map.get_mut(token) {
            entries.retain(|entry| entry.sequence != sequence);
            if entries.is_empty() {
                map.remove(token);
            }
        }
    }
}

fn cancel_in_flight_request(token: &str, request_key: &str) {
    if let Ok(map) = IN_FLIGHT.lock() {
        for entry in map.get(token).into_iter().flatten() {
            if entry.request_key == request_key {
                entry.abort.abort();
            }
        }
    }
}

/// Aborts every running request made with this token (TypeScript `cancelTurn`). Called when
/// the turn that minted the token ends.
pub(crate) fn cancel_in_flight_requests(token: &str) {
    let entries = IN_FLIGHT
        .lock()
        .ok()
        .and_then(|mut map| map.remove(token))
        .unwrap_or_default();
    for entry in entries {
        entry.abort.abort();
    }
}

pub(crate) fn request_key(id: &Value) -> String {
    // `1` and `"1"` are different ids.
    id.to_string()
}

pub(crate) fn rpc_result(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub(crate) fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

pub(crate) fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

/// TypeScript `invalidSessionResponse`: the credential is unusable, so nothing runs.
fn invalid_session(code: &str, message: &str, retry: &str) -> Response {
    let mut body = rpc_error(&Value::Null, JSON_RPC_INVALID_REQUEST, message);
    body["data"] = json!({ "code": code, "retry": retry });
    reply(StatusCode::UNAUTHORIZED, body)
}

/// TypeScript's caller checks: the thread must still exist and still belong to the provider
/// the token was minted for.
fn authority_failure(state: &AppState, grant: &Grant) -> Option<Response> {
    let caller = grant.caller.as_ref()?;
    // Without a database nothing can be checked; the tools then report it themselves.
    let db = state.db.as_ref()?.lock().ok()?;
    let shell = db.get_thread_shell_json(&caller.thread_id).ok()?;
    drop(db);
    let Some(shell) = shell else {
        return Some(invalid_session(
            "thread-gone",
            "Bearer token refers to a thread that no longer exists. Do not retry; the thread is gone.",
            "do-not-retry",
        ));
    };
    let provider = grant.provider.as_deref()?;
    let live = shell["session"]["providerName"]
        .as_str()
        .or_else(|| shell["modelSelection"]["provider"].as_str());
    (live != Some(provider)).then(|| {
        invalid_session(
            "provider-mismatch",
            "caller_session_inactive: Provider session no longer owns this thread. Do not retry with this token; re-lease thread ownership before calling again.",
            "re-lease",
        )
    })
}

/// TypeScript `parseMcpMessage`.
pub(crate) enum Message {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    Response,
    Invalid {
        id: Value,
    },
}

pub(crate) fn parse_message(raw: &Value) -> Message {
    let Some(record) = raw.as_object() else {
        return Message::Invalid { id: Value::Null };
    };
    let raw_id = record.get("id");
    let id = match raw_id {
        Some(v @ (Value::String(_) | Value::Number(_))) => v.clone(),
        _ => Value::Null,
    };
    if record.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Message::Invalid { id };
    }
    let method = record
        .get("method")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty());
    let Some(method) = method else {
        if record.contains_key("result") || record.contains_key("error") {
            return Message::Response;
        }
        return Message::Invalid { id };
    };
    let params = record
        .get("params")
        .filter(|p| p.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    match raw_id {
        None => Message::Notification {
            method: method.to_string(),
            params,
        },
        Some(Value::String(_) | Value::Number(_) | Value::Null) => Message::Request {
            id,
            method: method.to_string(),
            params,
        },
        Some(_) => Message::Invalid { id: Value::Null },
    }
}

/// TypeScript `negotiateMcpProtocolVersion`.
pub(crate) fn negotiate_protocol_version(requested: &Value) -> &'static str {
    requested
        .as_str()
        .and_then(|v| {
            MCP_SUPPORTED_PROTOCOL_VERSIONS
                .into_iter()
                .find(|s| *s == v)
        })
        .unwrap_or(MCP_DEFAULT_PROTOCOL_VERSION)
}

async fn handle_request(
    state: &Arc<AppState>,
    token: &str,
    grant: &Grant,
    id: &Value,
    method: &str,
    params: Value,
) -> Value {
    let upstream = crate::rpc::server_and_provider::mcp::SessionUpstream { state, token };
    let code_mode = grant
        .caller
        .as_ref()
        .map(|caller| CodeMode::new(state, caller, &grant.code_mode_connectors, &upstream));
    match method {
        "initialize" => rpc_result(
            id,
            json!({
                "protocolVersion": negotiate_protocol_version(&params["protocolVersion"]),
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "saint", "title": "Saint App Control", "version": "1.0.0" },
                "instructions": instructions(grant.writable),
            }),
        ),
        "ping" => rpc_result(id, json!({})),
        "tools/list" => {
            let mut tools = crate::agent_gateway::definitions(state, grant.caller.as_ref());
            if let Some(code_mode) = &code_mode {
                tools.extend(code_mode.definitions().await);
            }
            // Shows whether a provider really loaded the harness in this session.
            tracing::info!(
                thread_id = grant.caller.as_ref().map(|c| c.thread_id.as_str()),
                provider = grant.provider.as_deref(),
                tools = tools.len(),
                "Saint tools listed"
            );
            rpc_result(id, json!({ "tools": tools }))
        }
        "tools/call" => {
            let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                return rpc_error(id, JSON_RPC_INVALID_PARAMS, "Missing tool name.");
            };
            let mut tool_name = tool_name.to_string();
            let mut arguments = params
                .get("arguments")
                .filter(|a| a.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            if tool_name == crate::agent_gateway::SAINT_TOOLS_INDEX_TOOL {
                // Code Mode's own tools are listed next to the gateway's, not among them.
                if let (Some(code_mode), Some(wanted)) = (&code_mode, arguments["name"].as_str()) {
                    let definitions = code_mode.definitions().await;
                    if let Some(tool) = definitions.iter().find(|tool| tool["name"] == wanted) {
                        let described = json!({ "group": Value::Null, "tools": [{
                            "name": wanted,
                            "description": tool["description"],
                            "inputSchema": tool["inputSchema"],
                        }] });
                        let content = json!([{ "type": "text", "text": described.to_string() }]);
                        return rpc_result(id, json!({ "content": content }));
                    }
                }
                let described =
                    crate::agent_gateway::describe_tools(state, grant.caller.as_ref(), &arguments);
                return rpc_result(id, described);
            }
            // `saint_tool_call` runs the named tool exactly like a direct call.
            if tool_name == crate::agent_gateway::SAINT_TOOL_DISPATCH_TOOL {
                match crate::agent_gateway::unwrap_dispatch(&arguments) {
                    Ok((name, inner)) => (tool_name, arguments) = (name, inner),
                    Err(result) => return rpc_result(id, result),
                }
            }
            let tool_name = tool_name.as_str();
            let result = match &code_mode {
                Some(code_mode) if is_code_mode_tool(tool_name) => {
                    Some(code_mode.call(tool_name, &arguments).await)
                }
                _ => {
                    crate::agent_gateway::call(state, grant.caller.as_ref(), tool_name, arguments)
                        .await
                }
            };
            match result {
                Some(mut result) => {
                    // Codex and deferred lists call a tool without having seen its schema either.
                    let hint = crate::agent_gateway::schema_hint(tool_name, &result);
                    if let (Some(hint), Some(content)) = (hint, result["content"].as_array_mut()) {
                        content.push(json!({ "type": "text", "text": hint }));
                    }
                    // TypeScript `resolveContextPressureHint`: a successful result may carry the
                    // fork-continue suggestion.
                    if result["isError"] != true {
                        let hint = crate::agent_gateway::context_pressure_hint(
                            state,
                            grant.caller.as_ref(),
                            tool_name,
                        );
                        if let (Some(hint), Some(content)) =
                            (hint, result["content"].as_array_mut())
                        {
                            content.push(json!({ "type": "text", "text": hint }));
                        }
                    }
                    rpc_result(id, result)
                }
                None => rpc_error(
                    id,
                    JSON_RPC_INVALID_PARAMS,
                    &format!("Unknown tool \"{tool_name}\"."),
                ),
            }
        }
        other => rpc_error(
            id,
            JSON_RPC_METHOD_NOT_FOUND,
            &format!("Method \"{other}\" is not supported."),
        ),
    }
}

/// Reads at most 1 MiB of body (TypeScript `readMcpJsonBody`).
pub(crate) async fn read_json_body(headers: &HeaderMap, body: Body) -> Result<Value, Response> {
    let too_large = || {
        reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            rpc_error(
                &Value::Null,
                JSON_RPC_INVALID_REQUEST,
                "Request body exceeds the 1 MiB limit.",
            ),
        )
    };
    let declared = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if declared.is_some_and(|n| n > MCP_MAX_BODY_BYTES as u64) {
        return Err(too_large());
    }
    let invalid = || {
        reply(
            StatusCode::BAD_REQUEST,
            rpc_error(&Value::Null, JSON_RPC_PARSE_ERROR, "Invalid JSON body."),
        )
    };
    let bytes = match axum::body::to_bytes(body, MCP_MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => {
            let mut source: Option<&dyn std::error::Error> = Some(&error);
            while let Some(current) = source {
                if current.to_string() == "length limit exceeded" {
                    return Err(too_large());
                }
                source = current.source();
            }
            return Err(invalid());
        }
    };
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

pub async fn post_mcp_fast_tools(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let found = state.fast_tools_grants.lock().ok().and_then(|g| {
        g.iter()
            .find(|(key, _)| authorize_request(&headers, key))
            .map(|(key, grant)| (key.clone(), grant.clone()))
    });
    let Some((token, grant)) = found else {
        return reply(
            StatusCode::UNAUTHORIZED,
            rpc_error(
                &Value::Null,
                JSON_RPC_INVALID_REQUEST,
                "caller_session_inactive: Missing, revoked, or invalid provider-session credential.",
            ),
        );
    };
    let body = match read_json_body(&headers, body).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if let Some(response) = authority_failure(&state, &grant) {
        return response;
    }

    let is_batch = body.is_array();
    let raw_messages = match body {
        Value::Array(items) => items,
        single => vec![single],
    };
    let bad_request = |message: &str, id: &Value| {
        reply(
            StatusCode::BAD_REQUEST,
            rpc_error(id, JSON_RPC_INVALID_REQUEST, message),
        )
    };
    if raw_messages.is_empty() {
        return bad_request("Empty JSON-RPC batch.", &Value::Null);
    }
    if raw_messages.len() > MCP_MAX_BATCH_MESSAGES {
        return bad_request(
            &format!("JSON-RPC batches may contain at most {MCP_MAX_BATCH_MESSAGES} messages."),
            &Value::Null,
        );
    }
    let messages: Vec<Message> = raw_messages.iter().map(parse_message).collect();
    let mut request_ids = HashSet::new();
    for message in &messages {
        if let Message::Request { id, .. } = message {
            if !request_ids.insert(request_key(id)) {
                return bad_request(
                    &format!("Duplicate JSON-RPC request id {id} in one batch."),
                    id,
                );
            }
        }
    }

    enum Slot {
        None,
        Immediate(Value),
        Running {
            id: Value,
            sequence: u64,
            handle: tokio::task::JoinHandle<Value>,
        },
    }
    let grant = Arc::new(grant);
    let mut slots = Vec::with_capacity(messages.len());
    let mut cancelled = Vec::new();
    // Start every request before awaiting any, so a cancellation anywhere in the batch can
    // reach its target.
    for message in messages {
        match message {
            Message::Request { id, method, params } => {
                let (state, grant, task_id) = (state.clone(), grant.clone(), id.clone());
                let session = token.clone();
                let handle = tokio::spawn(async move {
                    handle_request(&state, &session, &grant, &task_id, &method, params).await
                });
                let sequence = register_in_flight(&token, request_key(&id), handle.abort_handle());
                slots.push(Slot::Running {
                    id,
                    sequence,
                    handle,
                });
            }
            Message::Notification { method, params } => {
                if method == "notifications/cancelled" {
                    if let Some(id @ (Value::String(_) | Value::Number(_))) =
                        params.get("requestId")
                    {
                        cancelled.push(request_key(id));
                    }
                }
                slots.push(Slot::None);
            }
            Message::Response => slots.push(Slot::None),
            Message::Invalid { id } => slots.push(Slot::Immediate(rpc_error(
                &id,
                JSON_RPC_INVALID_REQUEST,
                "Invalid JSON-RPC message.",
            ))),
        }
    }
    // The turn may have ended while these requests were being registered.
    let revoked = state
        .fast_tools_grants
        .lock()
        .map_or(true, |g| !g.contains_key(&token));
    if revoked {
        cancel_in_flight_requests(&token);
    }
    for key in &cancelled {
        cancel_in_flight_request(&token, key);
    }

    let mut responses = Vec::new();
    for slot in slots {
        match slot {
            Slot::None => {}
            Slot::Immediate(response) => responses.push(response),
            Slot::Running {
                id,
                sequence,
                handle,
            } => {
                let outcome = handle.await;
                unregister_in_flight(&token, sequence);
                match outcome {
                    Ok(response) => responses.push(response),
                    // A cancelled request gets no response.
                    Err(error) if error.is_cancelled() => {}
                    Err(error) => responses.push(rpc_result(
                        &id,
                        json!({
                            "content": [{ "type": "text", "text": format!("Tool call failed: {error}") }],
                            "isError": true,
                        }),
                    )),
                }
            }
        }
    }
    match responses.len() {
        0 => StatusCode::ACCEPTED.into_response(),
        _ if is_batch => reply(StatusCode::OK, Value::Array(responses)),
        _ => reply(StatusCode::OK, responses.swap_remove(0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn post(state: &Arc<AppState>, token: &str, body: Value) -> (StatusCode, Value) {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        let response =
            post_mcp_fast_tools(State(state.clone()), headers, Body::from(body.to_string())).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn batches_answer_like_typescript() {
        let fixture = crate::rpc::features::tests::test_state();
        let state = fixture.0.clone();
        let grant = Grant {
            writable: false,
            connectors: Vec::new(),
            code_mode_connectors: Vec::new(),
            desktop: None,
            caller: None,
            provider: None,
        };
        state
            .fast_tools_grants
            .lock()
            .unwrap()
            .insert("tok".into(), grant);

        let (status, body) = post(&state, "nope", json!({})).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], JSON_RPC_INVALID_REQUEST);

        let (status, body) = post(
            &state,
            "tok",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(body["result"]["serverInfo"]["name"], "saint");

        let (status, body) = post(
            &state,
            "tok",
            json!([
                {"jsonrpc":"2.0","method":"notifications/initialized"},
                {"jsonrpc":"2.0","id":"a","method":"ping"},
                {"id":2,"method":"ping"},
                {"jsonrpc":"2.0","id":3,"method":"tools/call","params":{}},
                {"jsonrpc":"2.0","id":4,"method":"nope"},
            ]),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!([
                {"jsonrpc":"2.0","id":"a","result":{}},
                {"jsonrpc":"2.0","id":2,"error":{"code":-32600,"message":"Invalid JSON-RPC message."}},
                {"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"Missing tool name."}},
                {"jsonrpc":"2.0","id":4,"error":{"code":-32601,"message":"Method \"nope\" is not supported."}},
            ])
        );

        let (status, _) = post(
            &state,
            "tok",
            json!({"jsonrpc":"2.0","method":"notifications/x"}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, body) = post(&state, "tok", json!([])).await;
        assert_eq!(
            (status, body["error"]["message"].clone()),
            (StatusCode::BAD_REQUEST, json!("Empty JSON-RPC batch."))
        );
        let ping = json!({"jsonrpc":"2.0","id":1,"method":"ping"});
        let (status, body) = post(&state, "tok", json!([ping, ping])).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["error"]["message"],
            "Duplicate JSON-RPC request id 1 in one batch."
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer tok".parse().unwrap(),
        );
        let response =
            post_mcp_fast_tools(State(state.clone()), headers.clone(), Body::from("{")).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let large = Body::from(vec![b' '; MCP_MAX_BODY_BYTES + 1]);
        let response = post_mcp_fast_tools(State(state.clone()), headers, large).await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn hidden_tools_are_reached_through_the_dispatcher() {
        let (state, _tmp, _root) = crate::agent_gateway::fast_file_tools_test_setup();
        let caller = crate::agent_gateway::GatewayCaller {
            thread_id: "t-1".into(),
            turn_id: Some("t-1:turn".into()),
            workspace_write: true,
            background_turn: None,
        };
        let grant = Grant {
            writable: true,
            connectors: Vec::new(),
            code_mode_connectors: Vec::new(),
            desktop: None,
            caller: Some(caller),
            provider: None,
        };
        state
            .fast_tools_grants
            .lock()
            .unwrap()
            .insert("tok".into(), grant);
        let call = |name: &str, arguments: Value| json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}});
        let text = |body: &Value| -> Value {
            serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
        };

        let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
        let (_, body) = post(&state, "tok", list).await;
        let listed: Vec<&str> = body["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(
            listed[listed.len() - 4..],
            [
                "saint_tools",
                "saint_tool_call",
                "saint_api_search",
                "saint_api_execute"
            ]
        );
        // A snippet reaches a hidden tool, also when Code Mode itself is dispatched.
        let snippet = json!({"code": "Array.isArray((await api.saint.todos.listTodos()).todos)"});
        let nested = json!({"name": "saint_api_execute", "arguments": snippet});
        for request in [
            call("saint_api_execute", snippet.clone()),
            call("saint_tool_call", nested),
        ] {
            let (_, body) = post(&state, "tok", request).await;
            assert_eq!(text(&body)["result"], true, "{body}");
        }

        let (_, body) = post(&state, "tok", call("saint_tools", json!({}))).await;
        let groups = text(&body)["groups"].clone();
        assert!(groups
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["group"] == "todo"));
        let (_, body) = post(&state, "tok", call("saint_tools", json!({"group": "todo"}))).await;
        assert_eq!(text(&body)["tools"][0]["name"], "saint_create_todo");
        for unknown in [json!({"group": "nope"}), json!({"name": "nope"})] {
            let (_, body) = post(&state, "tok", call("saint_tools", unknown)).await;
            assert_eq!(body["result"]["isError"], true);
        }
        // One tool by name, also when a model sends the name as the group, hidden or not.
        for (wanted, group) in [
            (json!({"name": "saint_list_todos"}), json!("todo")),
            (json!({"group": "saint_list_todos"}), json!("todo")),
            (json!({"name": "saint_list_threads"}), Value::Null),
            (json!({"name": "saint_api_execute"}), Value::Null),
        ] {
            let (_, body) = post(&state, "tok", call("saint_tools", wanted.clone())).await;
            let answer = text(&body);
            assert_eq!(answer["group"], group, "{wanted}");
            assert_eq!(answer["tools"].as_array().unwrap().len(), 1);
            assert!(answer["tools"][0]["inputSchema"].is_object());
        }

        let (_, body) = post(
            &state,
            "tok",
            call(
                "saint_tool_call",
                json!({"name": "saint_list_todos", "arguments": {}}),
            ),
        )
        .await;
        assert!(body["result"]["isError"] != true, "{body}");
        // Wrong arguments come back with the schema of the tool that was meant.
        let wrong = json!({"name": "saint_create_todo", "arguments": {"title": "x"}});
        let (_, body) = post(&state, "tok", call("saint_tool_call", wrong)).await;
        assert_eq!(body["result"]["isError"], true);
        let hint = body["result"]["content"][1]["text"].as_str().unwrap();
        assert!(hint.starts_with("Input schema of saint_create_todo: {"), "{hint}");
        // A read without an ID, or with a word for it, is about the caller's own thread.
        for arguments in [json!({}), json!({"threadId": "self"}), json!({"threadId": "t-1"})] {
            let own = json!({"name": "saint_read_thread_activity", "arguments": arguments});
            let (_, body) = post(&state, "tok", call("saint_tool_call", own)).await;
            assert!(body["result"]["isError"] != true, "{body}");
        }
        let (_, body) = post(
            &state,
            "tok",
            call("saint_tool_call", json!({"name": "saint_tool_call"})),
        )
        .await;
        assert_eq!(body["result"]["isError"], true);
        let (_, body) = post(
            &state,
            "tok",
            call("saint_tool_call", json!({"name": "nope"})),
        )
        .await;
        assert_eq!(body["error"]["message"], "Unknown tool \"nope\".");
    }

    #[tokio::test]
    async fn cancellation_aborts_running_requests() {
        let handle = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            json!(null)
        });
        register_in_flight("cancel-tok", request_key(&json!(7)), handle.abort_handle());
        cancel_in_flight_request("cancel-tok", &request_key(&json!("7")));
        cancel_in_flight_request("cancel-tok", &request_key(&json!(7)));
        assert!(handle.await.unwrap_err().is_cancelled());

        let handle = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            json!(null)
        });
        register_in_flight("turn-tok", request_key(&json!(1)), handle.abort_handle());
        cancel_in_flight_requests("turn-tok");
        assert!(handle.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn bearer_tokens_parse_like_typescript() {
        let headers = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(axum::http::header::AUTHORIZATION, value.parse().unwrap());
            headers
        };
        assert_eq!(bearer_token(&headers("Bearer abc")), Some("abc"));
        assert_eq!(bearer_token(&headers("  bearer \t abc  ")), Some("abc"));
        assert_eq!(bearer_token(&headers("Bearerabc")), None);
        assert_eq!(bearer_token(&headers("Bearer   ")), None);
        assert_eq!(bearer_token(&headers("Basic abc")), None);
    }

    #[test]
    fn messages_classify_like_typescript() {
        assert!(matches!(
            parse_message(&json!({"jsonrpc":"2.0","id":1,"method":"ping"})),
            Message::Request { .. }
        ));
        assert!(matches!(
            parse_message(&json!({"jsonrpc":"2.0","method":"notifications/initialized"})),
            Message::Notification { .. }
        ));
        assert!(matches!(
            parse_message(&json!({"jsonrpc":"2.0","id":1,"result":{}})),
            Message::Response
        ));
        assert!(matches!(
            parse_message(&json!({"id":1,"method":"ping"})),
            Message::Invalid { id } if id == json!(1)
        ));
        assert!(matches!(
            parse_message(&json!({"jsonrpc":"2.0","id":{},"method":"ping"})),
            Message::Invalid { id } if id.is_null()
        ));
        assert_eq!(
            negotiate_protocol_version(&json!("2024-11-05")),
            "2024-11-05"
        );
        assert_eq!(
            negotiate_protocol_version(&json!("1999")),
            MCP_DEFAULT_PROTOCOL_VERSION
        );
    }
}
