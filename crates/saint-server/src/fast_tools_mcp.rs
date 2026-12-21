//! In-process MCP Streamable HTTP endpoint serving the agent gateway tools, the fast file
//! tools among them (`agent_gateway::fast_file_tools`), to local and remote provider CLIs.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::AppState;

const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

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

pub(crate) fn authorize_request(headers: &HeaderMap, expected_token: &str) -> bool {
    let Some(raw) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(token) = raw.strip_prefix("Bearer ").map(str::trim) else {
        return false;
    };
    !token.is_empty() && constant_time_eq(expected_token.as_bytes(), token.as_bytes())
}

pub(crate) type Grants = Arc<std::sync::Mutex<HashMap<String, Grant>>>;
#[derive(Clone)]
pub(crate) struct Grant {
    pub writable: bool,
    pub connectors: Vec<(String, String)>,
    /// The provider turn this token was minted for; agent gateway tools act as it.
    pub caller: Option<crate::agent_gateway::GatewayCaller>,
}
pub async fn post_mcp_fast_tools(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(grant) = state.fast_tools_grants.lock().ok().and_then(|g| {
        g.iter()
            .find(|(key, _)| authorize_request(&headers, key))
            .map(|(_, v)| v.clone())
    }) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Unauthorized" })),
        )
            .into_response();
    };

    let id = body.get("id").cloned();
    let method = body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = body.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications (no `id`) return 202 Accepted per MCP Streamable HTTP spec.
    if id.is_none() || method.starts_with("notifications/") {
        return StatusCode::ACCEPTED.into_response();
    }
    let id = id.unwrap();

    match method {
        "initialize" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "saint-fast-tools",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        }))
        .into_response(),
        "ping" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        }))
        .into_response(),
        "tools/list" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": crate::agent_gateway::definitions(&state, grant.caller.as_ref())
            }
        }))
        .into_response(),
        "tools/call" => {
            let tool_name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if let Some(result) = crate::agent_gateway::call(
                &state,
                grant.caller.as_ref(),
                &tool_name,
                arguments.clone(),
            )
            .await
            {
                return Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
                    .into_response();
            }

            // TypeScript `mcpTransport.ts`: an unknown name is INVALID_PARAMS.
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32602, "message": format!("Unknown tool \"{tool_name}\".") }
            }))
            .into_response()
        }
        other => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {other}")
            }
        }))
        .into_response(),
    }
}
