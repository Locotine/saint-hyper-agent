//! Saint's agent gateway tools (TypeScript `apps/server/src/agentGateway`): the `saint_*` MCP
//! tools a provider session uses to act on Saint itself. They are served next to the Fast
//! Tools on the per-turn MCP endpoint and know which thread and turn is calling.
//!
//! Each tool keeps TypeScript's name, input schema, required capability and active-turn rule.

use serde_json::{json, Value};

use crate::AppState;

pub(crate) mod automation_tools;
mod target;

/// The provider session calling a tool: its thread and the turn the credential was issued for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GatewayCaller {
    pub thread_id: String,
    pub turn_id: Option<String>,
}

/// TypeScript `PROVIDER_SESSION_CAPABILITIES`: what every provider session may do.
const PROVIDER_SESSION_CAPABILITIES: &[&str] = &[
    "thread:read",
    "thread:write",
    "automation:write",
    "diagnostics:read",
    "browser:control",
    "device:control",
    "flow:write",
    "sap:send",
];

/// One gateway tool: its served definition and the rules checked before its handler runs.
pub(crate) struct GatewayTool {
    pub definition: Value,
    pub required_capability: String,
    pub requires_active_turn: bool,
}

/// A tool failure the model reads as `{ "error": { code, message, details } }`
/// (TypeScript `gatewayToolErrorResult`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GatewayError {
    pub code: &'static str,
    pub message: String,
    pub details: Option<Value>,
}

impl GatewayError {
    pub fn new(code: &'static str, message: impl Into<String>, details: Option<Value>) -> Self {
        Self {
            code,
            message: message.into(),
            details,
        }
    }
}

/// How a tool failed: a structured gateway error, or plain text (TypeScript keeps the plain
/// text form for ordinary input errors).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ToolFailure {
    Gateway(GatewayError),
    Text(String),
}

impl From<String> for ToolFailure {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<&str> for ToolFailure {
    fn from(text: &str) -> Self {
        Self::Text(text.to_string())
    }
}

impl From<GatewayError> for ToolFailure {
    fn from(error: GatewayError) -> Self {
        Self::Gateway(error)
    }
}

/// TypeScript `mcpToolResultJson`: compact JSON text.
pub(crate) fn tool_result_json(value: &Value) -> Value {
    json!({ "content": [{ "type": "text", "text": value.to_string() }] })
}

/// TypeScript `mcpToolResultError` and `gatewayToolErrorResult`.
pub(crate) fn tool_result_failure(failure: &ToolFailure) -> Value {
    match failure {
        ToolFailure::Text(text) => {
            json!({ "content": [{ "type": "text", "text": text }], "isError": true })
        }
        ToolFailure::Gateway(error) => {
            let mut body = json!({ "code": error.code, "message": error.message });
            if let Some(details) = &error.details {
                body["details"] = details.clone();
            }
            let mut result = tool_result_json(&json!({ "error": body }));
            result["isError"] = json!(true);
            result
        }
    }
}

fn tools() -> &'static [GatewayTool] {
    static TOOLS: std::sync::OnceLock<Vec<GatewayTool>> = std::sync::OnceLock::new();
    TOOLS.get_or_init(automation_tools::tools)
}

/// The gateway tools a caller may see, in TypeScript order.
pub(crate) fn definitions(caller: Option<&GatewayCaller>) -> Vec<Value> {
    if caller.is_none() {
        return Vec::new();
    }
    tools()
        .iter()
        .filter(|tool| PROVIDER_SESSION_CAPABILITIES.contains(&tool.required_capability.as_str()))
        .map(|tool| tool.definition.clone())
        .collect()
}

/// TypeScript `assertCallerTurnActive`: a write is only accepted from the exact turn the
/// credential was issued for while that turn is still running.
fn assert_caller_turn_active(state: &AppState, caller: &GatewayCaller) -> Result<(), GatewayError> {
    let Some(turn_id) = caller.turn_id.as_deref() else {
        return Err(GatewayError::new(
            "caller_turn_inactive",
            "This Saint write was rejected because this credential had no write authority for the exact active turn when the MCP request arrived.",
            Some(json!({ "callerThreadId": caller.thread_id, "latestTurnId": Value::Null })),
        ));
    };
    let shell = state
        .db
        .as_ref()
        .and_then(|db| {
            db.lock()
                .ok()?
                .get_thread_shell_json(&caller.thread_id)
                .ok()
        })
        .flatten();
    let Some(shell) = shell else {
        return Err(GatewayError::new(
            "caller_turn_inactive",
            "This Saint write was rejected because the caller thread could no longer be verified.",
            Some(json!({
                "callerThreadId": caller.thread_id,
                "error": format!("Thread \"{}\" was not found.", caller.thread_id),
            })),
        ));
    };
    let latest = &shell["latestTurn"];
    if latest["state"] != "running" || latest["turnId"] != turn_id {
        return Err(GatewayError::new(
            "caller_turn_inactive",
            "This Saint write was rejected because the turn that received this MCP request is no longer active. In-flight requests cannot inherit authority from a later turn.",
            Some(json!({
                "callerThreadId": caller.thread_id,
                "authorizedTurnId": turn_id,
                "latestTurnId": latest["turnId"],
                "latestTurnState": latest["state"],
            })),
        ));
    }
    Ok(())
}

/// Runs a gateway tool for `caller` and returns the MCP tool result. Returns `None` when
/// `name` is not a gateway tool.
pub(crate) async fn call(
    state: &std::sync::Arc<AppState>,
    caller: Option<&GatewayCaller>,
    name: &str,
    args: Value,
) -> Option<Value> {
    let tool = tools()
        .iter()
        .find(|tool| tool.definition["name"] == name)?;
    let Some(caller) = caller else {
        return Some(tool_result_failure(&ToolFailure::Gateway(GatewayError::new(
            "caller_session_inactive",
            "This Saint write was rejected because its provider-session authority is no longer active.",
            None,
        ))));
    };
    if tool.requires_active_turn {
        if let Err(error) = assert_caller_turn_active(state, caller) {
            return Some(tool_result_failure(&ToolFailure::Gateway(error)));
        }
    }
    if !PROVIDER_SESSION_CAPABILITIES.contains(&tool.required_capability.as_str()) {
        return Some(tool_result_failure(&ToolFailure::Gateway(
            GatewayError::new(
                "capability_denied",
                format!(
                    "This provider session is not authorized for {}.",
                    tool.required_capability
                ),
                Some(json!({ "requiredCapability": tool.required_capability })),
            ),
        )));
    }
    let args = if args.is_object() { args } else { json!({}) };
    let outcome = automation_tools::call(state, caller, name, &args).await;
    Some(match outcome {
        Ok(value) => tool_result_json(&value),
        Err(failure) => tool_result_failure(&failure),
    })
}
