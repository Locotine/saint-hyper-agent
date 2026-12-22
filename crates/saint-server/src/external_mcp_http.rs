//! `/mcp/external` (TypeScript `externalMcp/httpRoute.ts` and the request half of
//! `ExternalMcpGateway.ts`): checks the integration's credential, counts and records every
//! tool call, and runs it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use saint_sqlite::repo_external_mcp::NewExternalAudit;
use serde_json::{json, Value};

use crate::agent_gateway::{tool_result_failure, ExternalClient, GatewayError, ToolFailure};
use crate::external_mcp_bridge::{verify_credential, VerifiedClient};
use crate::external_mcp_runtime::{runtime_proof, CHALLENGE_HEADER, RUNTIME_SECRET};
use crate::fast_tools_mcp::{
    bearer_token, negotiate_protocol_version, parse_message, read_json_body, reply, request_key,
    rpc_error, rpc_result, Message, JSON_RPC_INVALID_PARAMS, JSON_RPC_INVALID_REQUEST,
    JSON_RPC_METHOD_NOT_FOUND, MCP_MAX_BATCH_MESSAGES,
};
use crate::AppState;

const INSTRUCTIONS: &str = "This is Saint's loopback-only external integration. Call saint_overview first to discover the allowed projects (with on-disk paths), provider availability, and granted scopes. Call saint_capabilities with a projectId to choose an exact provider instanceId and model from the advertised catalog. Tools are restricted to the integration's allowed projects and scopes. Task creation is one task per stable requestId and defaults to a managed worktree with approval-required execution.";
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Bodies buffered at once, of every integration.
static BODY_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
/// `EXTERNAL_MCP_EXECUTION_SLOTS_PER_INTEGRATION`.
const MAX_RUNNING_PER_INTEGRATION: usize = 8;
const AUDIT_RETENTION_DAYS: i64 = 30;

/// Integrations are for programs on this machine only.
fn enabled(state: &AppState) -> bool {
    state.config.is_loopback() && state.config.public_url.is_none()
}

fn disabled() -> Response {
    reply(
        StatusCode::NOT_FOUND,
        json!({ "error": "External MCP is available only from a loopback-only Saint instance." }),
    )
}

fn transport_error(status: StatusCode, code: i64, message: &str) -> Response {
    reply(status, rpc_error(&Value::Null, code, message))
}

/// One running request of an integration (TypeScript `makeExternalMcpExecutionAdmission`).
struct Admission(String);

static RUNNING: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(Default::default);

impl Admission {
    fn take(integration_id: &str) -> Option<Self> {
        let mut running = RUNNING.lock().ok()?;
        let count = running.entry(integration_id.to_string()).or_default();
        if *count >= MAX_RUNNING_PER_INTEGRATION {
            return None;
        }
        *count += 1;
        Some(Self(integration_id.to_string()))
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        if let Ok(mut running) = RUNNING.lock() {
            if let Some(count) = running.get_mut(&self.0) {
                *count -= 1;
                if *count == 0 {
                    running.remove(&self.0);
                }
            }
        }
    }
}

/// The audit row of a running call. A call dropped half way (the client went away) is recorded
/// as ended early; a failing audit write never replaces the tool's result.
struct Audit {
    state: Arc<AppState>,
    id: String,
    done: bool,
}

impl Audit {
    fn write(&mut self, outcome: &str, created: &[String], detail: Option<&str>) {
        self.done = true;
        let Some(db) = self.state.db.as_ref().and_then(|db| db.lock().ok()) else {
            return;
        };
        if let Err(error) = db.finish_external_mcp_audit(&self.id, outcome, created, detail) {
            tracing::warn!(audit_id = %self.id, %error, "external MCP audit completion failed");
        }
    }

    fn fail(mut self, detail: &str) {
        self.write("error", &[], Some(detail));
    }
}

impl Drop for Audit {
    fn drop(&mut self) {
        if !self.done {
            let detail = "Tool call ended before audit completion.";
            self.write("error", &[], Some(detail));
        }
    }
}

/// TypeScript `beginAudit` with `readAuditMetadata`. Prompts are never recorded.
fn begin_audit(
    state: &Arc<AppState>,
    client: &VerifiedClient,
    tool: &str,
    args: &Value,
) -> Result<Audit, ToolFailure> {
    let error = |code: &'static str, message: String, details| -> ToolFailure {
        GatewayError::new(code, message, details).into()
    };
    let creating = tool == "saint_create_task";
    let default = |text: &'static str| creating.then_some(text);
    let now = chrono::Utc::now();
    let iso = |time: chrono::DateTime<chrono::Utc>| {
        time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    };
    let window_id = now.timestamp_millis().div_euclid(60_000);
    let id = format!("mcp_audit_{}", uuid::Uuid::new_v4());
    let admitted = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok())
        .ok_or("Database unavailable".to_string())
        .and_then(|db| {
            db.begin_external_mcp_audit(&NewExternalAudit {
                audit_id: &id,
                integration_id: &client.integration_id,
                tool,
                request_id: args["requestId"].as_str(),
                project_id: args["projectId"].as_str(),
                runtime_mode: args["runtimeMode"]
                    .as_str()
                    .or(default("approval-required")),
                environment: args["environment"].as_str().or(default("worktree")),
                now: &iso(now),
                window_id,
                rate_limit_audit_id: &format!("mcp_rate_{}_{window_id}", client.integration_id),
                retention_cutoff: &iso(now - chrono::Duration::days(AUDIT_RETENTION_DAYS)),
                rate_limit_per_minute: client.rate_limit_per_minute,
            })
            .map_err(|e| e.to_string())
        })
        .map_err(|cause| {
            tracing::warn!(%cause, "external MCP audit could not be recorded");
            error(
                "repository_error",
                "Could not record MCP audit metadata.".into(),
                None,
            )
        })?;
    match admitted {
        Some(true) => Ok(Audit {
            state: state.clone(),
            id,
            done: false,
        }),
        Some(false) => Err(error(
            "rate_limited",
            format!(
                "This integration exceeded its {}-call per-minute limit.",
                client.rate_limit_per_minute
            ),
            Some(json!({ "retryAfterMs": 1_000 })),
        )),
        None => Err(error(
            "external_credential_inactive",
            "The external MCP integration was revoked or expired.".into(),
            None,
        )),
    }
}

async fn call_tool(
    state: &Arc<AppState>,
    client: &VerifiedClient,
    id: &Value,
    params: &Value,
) -> Value {
    let Some(name) = params["name"].as_str() else {
        return rpc_error(id, JSON_RPC_INVALID_PARAMS, "Missing tool name.");
    };
    let args = params
        .get("arguments")
        .filter(|args| args.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut audit = match begin_audit(state, client, name, &args) {
        Ok(audit) => audit,
        Err(failure) => return rpc_result(id, tool_result_failure(&failure)),
    };
    let Some(capability) = ExternalClient::required_capability(name) else {
        audit.fail("Unknown external MCP tool.");
        return rpc_error(
            id,
            JSON_RPC_INVALID_PARAMS,
            &format!("Unknown tool \"{name}\"."),
        );
    };
    if !client.capabilities.iter().any(|c| c == capability) {
        audit.fail(&format!("Capability denied: {capability}."));
        let failure = GatewayError::new(
            "capability_denied",
            format!("This integration is not authorized for {capability}."),
            None,
        );
        return rpc_result(id, tool_result_failure(&failure.into()));
    }
    let external = Arc::new(ExternalClient::new(client.clone()));
    let result = external.call(state, name, args).await;
    let failed = result["isError"] == true;
    audit.write(
        if failed { "error" } else { "success" },
        &external.created_task_ids(name, &result),
        failed.then_some("Tool call returned an MCP error."),
    );
    rpc_result(id, result)
}

async fn handle_request(
    state: &Arc<AppState>,
    client: &VerifiedClient,
    id: &Value,
    method: &str,
    params: &Value,
) -> Value {
    let external = Arc::new(ExternalClient::new(client.clone()));
    if let Err(failure) = external.assert_active(state) {
        return rpc_result(id, tool_result_failure(&failure));
    }
    match method {
        "initialize" => rpc_result(
            id,
            json!({
                "protocolVersion": negotiate_protocol_version(&params["protocolVersion"]),
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "saint", "title": "Saint App Control", "version": "1.0.0" },
                "instructions": INSTRUCTIONS,
            }),
        ),
        "ping" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(id, json!({ "tools": external.definitions(state).await })),
        "tools/call" => call_tool(state, client, id, params).await,
        other => rpc_error(
            id,
            JSON_RPC_METHOD_NOT_FOUND,
            &format!("Method \"{other}\" is not supported."),
        ),
    }
}

/// TypeScript `handleVerifiedPost`: one message or a batch, run in order.
async fn handle_verified(state: &Arc<AppState>, client: &VerifiedClient, body: Value) -> Response {
    let is_batch = body.is_array();
    let messages = match body {
        Value::Array(messages) => messages,
        message => vec![message],
    };
    let bad = |id: &Value, message: &str| {
        reply(
            StatusCode::BAD_REQUEST,
            rpc_error(id, JSON_RPC_INVALID_REQUEST, message),
        )
    };
    if messages.is_empty() {
        return bad(&Value::Null, "Empty JSON-RPC batch.");
    }
    if messages.len() > MCP_MAX_BATCH_MESSAGES {
        return bad(
            &Value::Null,
            &format!("JSON-RPC batches may contain at most {MCP_MAX_BATCH_MESSAGES} messages."),
        );
    }
    let messages: Vec<Message> = messages.iter().map(parse_message).collect();
    // Checked before anything runs: a refused batch must not have created half of its work.
    let mut ids = HashSet::new();
    for message in &messages {
        if let Message::Request { id, .. } = message {
            if !ids.insert(request_key(id)) {
                return bad(
                    id,
                    &format!("Duplicate JSON-RPC request id {id} in one batch."),
                );
            }
        }
    }
    let mut responses = Vec::new();
    for message in messages {
        match message {
            Message::Request { id, method, params } => {
                responses.push(handle_request(state, client, &id, &method, &params).await);
            }
            Message::Invalid { id } => responses.push(rpc_error(
                &id,
                JSON_RPC_INVALID_REQUEST,
                "Invalid JSON-RPC message.",
            )),
            Message::Notification { .. } | Message::Response => {}
        }
    }
    if responses.is_empty() {
        return StatusCode::ACCEPTED.into_response();
    }
    let body = if is_batch {
        Value::Array(responses)
    } else {
        responses.remove(0)
    };
    reply(StatusCode::OK, body)
}

/// `POST /mcp/external`.
pub(crate) async fn post(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !enabled(&state) {
        return disabled();
    }
    let verified = match (bearer_token(&headers), state.db.as_ref()) {
        (None, _) => Ok(None),
        (Some(_), None) => Err("Database unavailable".to_string()),
        (Some(token), Some(db)) => db
            .lock()
            .map_err(|_| "Database lock poisoned".to_string())
            .and_then(|db| verify_credential(&db, token)),
    };
    let client = match verified {
        Ok(Some(client)) => client,
        Ok(None) => {
            return transport_error(
                StatusCode::UNAUTHORIZED,
                JSON_RPC_INVALID_REQUEST,
                "external_credential_invalid: Missing, expired, revoked, or invalid external MCP credential.",
            )
        }
        Err(error) => {
            tracing::warn!(%error, "external MCP credential could not be verified");
            return transport_error(
                StatusCode::SERVICE_UNAVAILABLE,
                -32603,
                "external_service_unavailable: External MCP credential verification is temporarily unavailable.",
            );
        }
    };
    let read = async {
        let _slot = BODY_SLOTS.acquire().await;
        read_json_body(&headers, body).await
    };
    let body = match tokio::time::timeout(BODY_READ_TIMEOUT, read).await {
        Ok(Ok(body)) => body,
        Ok(Err(response)) => return response,
        Err(_) => {
            let mut response = transport_error(
                StatusCode::REQUEST_TIMEOUT,
                JSON_RPC_INVALID_REQUEST,
                "Request body read timed out.",
            );
            let close = HeaderValue::from_static("close");
            response.headers_mut().insert(header::CONNECTION, close);
            return response;
        }
    };
    let Some(_running) = Admission::take(&client.integration_id) else {
        return transport_error(
            StatusCode::TOO_MANY_REQUESTS,
            -32000,
            "external_concurrency_limit: Too many requests are already running for this integration.",
        );
    };
    handle_verified(&state, &client, body).await
}

/// `GET` and `DELETE /mcp/external`: there is no stream to open and no session to end.
pub(crate) async fn method_not_allowed(State(state): State<Arc<AppState>>) -> Response {
    if !enabled(&state) {
        return disabled();
    }
    let allow = [(header::ALLOW, "POST")];
    (StatusCode::METHOD_NOT_ALLOWED, allow, "Method Not Allowed").into_response()
}

/// `POST /api/mcp/external/runtime-challenge`: proves this is the server that wrote the runtime
/// file.
pub(crate) async fn runtime_challenge(headers: HeaderMap) -> Response {
    let nonce = headers.get(CHALLENGE_HEADER).and_then(|v| v.to_str().ok());
    match nonce.filter(|nonce| (24..=128).contains(&nonce.len())) {
        Some(nonce) => {
            Json(json!({ "proof": runtime_proof(&RUNTIME_SECRET, nonce) })).into_response()
        }
        None => reply(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid runtime challenge." }),
        ),
    }
}
