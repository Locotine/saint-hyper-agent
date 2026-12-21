//! In-process MCP Streamable HTTP endpoint exposing Saint's native Rust Fast Tools
//! (`saint_repo_map`, `saint_code_read`, `saint_code_search`, `saint_write_file`,
//! `saint_patch_lines`, `saint_replace_in_files`, `saint_patch_structured`,
//! `saint_syntax_check`, `saint_batch`) to local and remote provider CLIs.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use saint_fast_tools::patch::{execute_patch_lines, FastToolsPatchLinesRequest};
use saint_fast_tools::paths::read_workspace_text_file;
use saint_fast_tools::read::{execute_read, FastToolsReadRequest};
use saint_fast_tools::replace::{execute_replace_in_files, FastToolsReplaceInFilesRequest};
use saint_fast_tools::repomap::{execute_repo_map, FastToolsRepoMapRequest};
use saint_fast_tools::search::{execute_search, FastToolsSearchRequest};
use saint_fast_tools::structured::{execute_patch_structured, FastToolsPatchStructuredRequest};
use saint_fast_tools::syntax::check_syntax_text;
use saint_fast_tools::write::{execute_write_file, FastToolsWriteFileRequest};
use saint_fast_tools::FastToolsError;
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
    pub cwd: String,
    pub writable: bool,
    pub connectors: Vec<(String, String)>,
    /// The provider turn this token was minted for; agent gateway tools act as it.
    pub caller: Option<crate::agent_gateway::GatewayCaller>,
}
impl Grant {
    fn allows(&self, name: &str) -> bool {
        self.writable
            || matches!(
                name,
                "saint_repo_map"
                    | "saint_code_read"
                    | "saint_code_search"
                    | "saint_syntax_check"
                    | "saint_batch"
            )
    }
}
fn tool_definitions() -> Value {
    json!([
        {
            "name": "saint_repo_map",
            "description": "Generate a compact, PageRank-ranked repository symbol map within a token budget.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "budgetTokens": { "type": "integer", "description": "Max approximate token budget (default 1500, max 8000)." },
                    "focusPaths": { "type": "array", "items": { "type": "string" } },
                    "glob": { "type": "string" }
                }
            }
        },
        {
            "name": "saint_code_read",
            "description": "Read a workspace file with hashline anchors, outline mode, or line range.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string" },
                    "mode": { "type": "string", "enum": ["lines", "outline", "symbol"] },
                    "start": { "type": "integer" },
                    "end": { "type": "integer" },
                    "symbol": { "type": "string" },
                    "ifNoneMatch": { "type": "string" }
                }
            }
        },
        {
            "name": "saint_code_search",
            "description": "Fast parallel ripgrep-backed regex/literal search across the workspace.",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": { "type": "string" },
                    "regex": { "type": "boolean" },
                    "caseSensitive": { "type": "boolean" },
                    "glob": { "type": "string" },
                    "limit": { "type": "integer" },
                    "context": { "type": "integer" }
                }
            }
        },
        {
            "name": "saint_write_file",
            "description": "Create or overwrite a workspace file atomically with optional etag guard.",
            "inputSchema": {
                "type": "object",
                "required": ["path", "content"],
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "overwrite": { "type": "boolean" },
                    "expectedEtag": { "type": "string" }
                }
            }
        },
        {
            "name": "saint_patch_lines",
            "description": "Apply etag/hashline-verified line edits atomically to a workspace file.",
            "inputSchema": {
                "type": "object",
                "required": ["path", "edits"],
                "properties": {
                    "path": { "type": "string" },
                    "expectedEtag": { "type": "string" },
                    "edits": { "type": "array", "items": { "type": "object" } }
                }
            }
        },
        {
            "name": "saint_replace_in_files",
            "description": "Search and replace across multiple workspace files atomically.",
            "inputSchema": {
                "type": "object",
                "required": ["find", "replace"],
                "properties": {
                    "find": { "type": "string" },
                    "replace": { "type": "string" },
                    "regex": { "type": "boolean" },
                    "caseSensitive": { "type": "boolean" },
                    "glob": { "type": "string" },
                    "dryRun": { "type": "boolean" }
                }
            }
        },
        {
            "name": "saint_patch_structured",
            "description": "Apply structured JSON/JSONC/TOML key-path edits preserving formatting and comments.",
            "inputSchema": {
                "type": "object",
                "required": ["path", "ops"],
                "properties": {
                    "path": { "type": "string" },
                    "expectedEtag": { "type": "string" },
                    "ops": { "type": "array", "items": { "type": "object" } }
                }
            }
        },
        {
            "name": "saint_syntax_check",
            "description": "Run fast built-in syntax validation on a workspace file.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string" }
                }
            }
        },
        {
            "name": "saint_batch",
            "description": "Execute multiple fast tool operations in a single call to reduce round-trips.",
            "inputSchema": {
                "type": "object",
                "required": ["calls"],
                "properties": {
                    "calls": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["tool"],
                            "properties": {
                                "tool": { "type": "string" },
                                "arguments": { "type": "object" }
                            }
                        }
                    }
                }
            }
        }
    ])
}

fn bind_workspace(mut args: Value, cwd: &str) -> Value {
    if let Some(obj) = args.as_object_mut() {
        obj.insert("cwd".into(), Value::String(cwd.into()));
    }
    args
}

fn dispatch_fast_tool_sync(
    tool_name: &str,
    raw_args: Value,
    grant: &Grant,
) -> Result<Value, FastToolsError> {
    if !grant.allows(tool_name) {
        return Err(FastToolsError::new(
            "permission_denied",
            "Tool requires write access",
        ));
    }
    let args = bind_workspace(raw_args, &grant.cwd);
    match tool_name {
        "saint_repo_map" | "repoMap" => {
            let req: FastToolsRepoMapRequest = serde_json::from_value(args).map_err(|err| {
                FastToolsError::new("invalid_input", format!("Invalid repoMap params: {err}"))
            })?;
            serde_json::to_value(execute_repo_map(&req)?)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "saint_code_read" | "read" => {
            let mut read_args = args;
            if let Some(obj) = read_args.as_object_mut() {
                if !obj.contains_key("mode") {
                    obj.insert("mode".to_string(), Value::String("lines".to_string()));
                }
            }
            let req: FastToolsReadRequest = serde_json::from_value(read_args).map_err(|err| {
                FastToolsError::new("invalid_input", format!("Invalid read params: {err}"))
            })?;
            serde_json::to_value(execute_read(&req)?)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "saint_code_search" | "search" => {
            let req: FastToolsSearchRequest = serde_json::from_value(args).map_err(|err| {
                FastToolsError::new("invalid_input", format!("Invalid search params: {err}"))
            })?;
            serde_json::to_value(execute_search(&req)?)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "saint_write_file" | "writeFile" => {
            let req: FastToolsWriteFileRequest = serde_json::from_value(args).map_err(|err| {
                FastToolsError::new("invalid_input", format!("Invalid writeFile params: {err}"))
            })?;
            serde_json::to_value(execute_write_file(&req)?)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "saint_patch_lines" | "patchLines" => {
            let req: FastToolsPatchLinesRequest = serde_json::from_value(args).map_err(|err| {
                FastToolsError::new("invalid_input", format!("Invalid patchLines params: {err}"))
            })?;
            serde_json::to_value(execute_patch_lines(&req)?)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "saint_replace_in_files" | "replaceInFiles" => {
            let req: FastToolsReplaceInFilesRequest =
                serde_json::from_value(args).map_err(|err| {
                    FastToolsError::new(
                        "invalid_input",
                        format!("Invalid replaceInFiles params: {err}"),
                    )
                })?;
            serde_json::to_value(execute_replace_in_files(&req)?)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "saint_patch_structured" | "saint_patch_json" | "patchStructured" => {
            let req: FastToolsPatchStructuredRequest =
                serde_json::from_value(args).map_err(|err| {
                    FastToolsError::new(
                        "invalid_input",
                        format!("Invalid patchStructured params: {err}"),
                    )
                })?;
            serde_json::to_value(execute_patch_structured(&req)?)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "saint_syntax_check" | "syntaxCheck" => {
            let cwd = args
                .get("cwd")
                .and_then(Value::as_str)
                .ok_or_else(|| FastToolsError::new("invalid_input", "Missing cwd"))?;
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| FastToolsError::new("invalid_input", "Missing path"))?;
            let file = read_workspace_text_file(cwd, path)?;
            let res = check_syntax_text(&file.file.relative_path, &file.text);
            serde_json::to_value(res)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "saint_batch" => {
            let calls = args
                .get("calls")
                .and_then(Value::as_array)
                .ok_or_else(|| FastToolsError::new("invalid_input", "Missing calls array"))?;
            if calls.len() > 32 {
                return Err(FastToolsError::new("invalid_input", "Maximum 32 calls"));
            }
            let mut results = Vec::with_capacity(calls.len());
            for call in calls {
                let sub_tool = call.get("tool").and_then(Value::as_str).unwrap_or_default();
                if matches!(sub_tool, "saint_batch" | "batch") {
                    results.push(json!({
                        "ok": false,
                        "error": { "code": "invalid_input", "message": "Nested saint_batch is not allowed" }
                    }));
                    continue;
                }
                let sub_args = call.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match dispatch_fast_tool_sync(sub_tool, sub_args, grant) {
                    Ok(val) => results.push(json!({ "ok": true, "result": val })),
                    Err(err) => results.push(json!({
                        "ok": false,
                        "error": { "code": err.code, "message": err.message }
                    })),
                }
            }
            Ok(json!({ "results": results }))
        }
        other => Err(FastToolsError::new(
            "unknown_tool",
            format!("Unknown fast tool: {other}"),
        )),
    }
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
                "tools": tool_definitions().as_array().unwrap().iter().filter(|v|grant.allows(v["name"].as_str().unwrap_or_default())).cloned().chain(crate::agent_gateway::definitions(&state, grant.caller.as_ref())).collect::<Vec<_>>()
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

            let outcome = tokio::task::spawn_blocking(move || {
                let result = dispatch_fast_tool_sync(&tool_name, arguments, &grant);
if result.is_ok() { tracing::debug!(tool = %tool_name, "Fast Tools success"); }
result
            })
            .await;

            match outcome {
                Ok(Ok(val)) => {
                    let text = serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_string());
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        }
                    }))
                    .into_response()
                }
                Ok(Err(err)) => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{
                            "type": "text",
                            "text": format!("[{}] {}", err.code, err.message)
                        }],
                        "isError": true
                    }
                }))
                .into_response(),
                Err(join_err) => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32603,
                        "message": format!("Fast tools worker failed: {join_err}")
                    }
                }))
                .into_response(),
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_batch_cannot_write() {
        let grant = Grant {
            cwd: ".".into(),
            writable: false,
            connectors: Vec::new(),
            caller: None,
        };
        let result = dispatch_fast_tool_sync(
            "saint_batch",
            json!({"calls":[{"tool":"saint_write_file"},{"tool":"patchLines"}]}),
            &grant,
        )
        .unwrap();
        for item in result["results"].as_array().unwrap() {
            assert_eq!(item["error"]["code"], "permission_denied");
        }
        assert_eq!(bind_workspace(json!({"cwd":"elsewhere"}), ".")["cwd"], ".");
    }
    #[test]
    fn dispatches_repo_map_and_batch_in_process() {
        let dir = std::env::temp_dir().join(format!("saint-ft-mcp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("hello.rs"),
            "pub fn greet() -> &'static str { \"hi\" }\n",
        )
        .unwrap();
        let cwd = dir.to_string_lossy().to_string();

        let map = dispatch_fast_tool_sync(
            "saint_repo_map",
            json!({}),
            &Grant {
                cwd: cwd.clone(),
                writable: false,
                connectors: Vec::new(),
                caller: None,
            },
        )
        .expect("repo_map succeeds");
        assert!(map.get("files").is_some() || map.get("entries").is_some() || map.is_object());

        let batch = dispatch_fast_tool_sync(
            "saint_batch",
            json!({
                "calls": [
                    { "tool": "saint_code_read", "arguments": { "path": "hello.rs" } },
                    { "tool": "saint_code_search", "arguments": { "query": "greet" } }
                ]
            }),
            &Grant {
                cwd: cwd.clone(),
                writable: false,
                connectors: Vec::new(),
                caller: None,
            },
        )
        .expect("batch succeeds");
        let results = batch["results"].as_array().expect("results array");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[1]["ok"], true);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
