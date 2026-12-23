//! Requests a provider puts to the user: the `approval.*` and `user-input.*` activity payloads
//! the web builds its cards from (TypeScript `providerRuntimeActivityProjection.ts`), and the
//! answers sent back to Codex. A request without a kind the web knows never renders, which
//! would leave the turn waiting for an answer nobody can give.

use serde_json::{json, Map, Value};

use crate::AppState;

const MAX_DETAIL_CHARS: usize = 2_000;
const MAX_DISPLAYED_PARAMS: usize = 12;
pub(crate) const ELICITATION: &str = "mcpServer/elicitation/request";
const PERMISSIONS: &str = "item/permissions/requestApproval";

/// The canonical request type of a Codex approval request.
pub(crate) fn codex_request_type(method: &str) -> &'static str {
    match method {
        "item/commandExecution/requestApproval" => "command_execution_approval",
        "item/fileRead/requestApproval" => "file_read_approval",
        "item/fileChange/requestApproval" => "file_change_approval",
        PERMISSIONS => "permissions_approval",
        _ => "tool_approval",
    }
}

/// TypeScript `canonicalRequestTypeFromAcpKind`.
pub(crate) fn acp_request_type(kind: Option<&str>) -> &'static str {
    match kind {
        Some("execute") => "exec_command_approval",
        Some("read") => "file_read_approval",
        Some("edit" | "delete" | "move") => "file_change_approval",
        _ => "tool_approval",
    }
}

fn request_kind(request_type: &str) -> &'static str {
    match request_type {
        "command_execution_approval" | "exec_command_approval" => "command",
        "file_read_approval" => "file-read",
        "file_change_approval" => "file-change",
        "permissions_approval" => "permissions",
        _ => "tool",
    }
}

/// The canonical request type of a Claude tool (TypeScript `classifyRequestType`). An MCP tool
/// is always a tool request, whatever its name says: allowing it for the session must not
/// allow every command or file change.
pub(crate) fn claude_request_type(tool: &str) -> &'static str {
    let name = tool.to_lowercase();
    if tool.starts_with("mcp__") {
        return "tool_approval";
    }
    if name == "read"
        || ["read file", "view", "grep", "glob", "search"]
            .iter()
            .any(|part| name.contains(part))
    {
        return "file_read_approval";
    }
    match crate::tool_rows::claude_item_type(tool) {
        "command_execution" => "command_execution_approval",
        "file_change" => "file_change_approval",
        _ => "tool_approval",
    }
}

/// What a Claude tool wants to do (TypeScript `summarizeToolRequest`). It is stored with the
/// card, so credentials are left out of the arguments.
pub(crate) fn claude_request_detail(tool: &str, input: &Value) -> String {
    let command = text(&input["command"]).or_else(|| text(&input["cmd"]));
    if let Some(command) = command {
        let command: String = command.chars().take(400).collect();
        return format!("{tool}: {}", command.trim_end());
    }
    let input = crate::thread_diagnostics::sanitize_diagnostic_value(input);
    let Some(fields) = input.as_object() else {
        return format!("{tool}: {}", truncated(&input.to_string(), 400, "..."));
    };
    // The path leads, or a long text before it would push it out of the shown part.
    let names_file = |key: &str| matches!(key, "file_path" | "notebook_path" | "path" | "filepath");
    let (paths, rest): (Vec<_>, Vec<_>) = fields.iter().partition(|(key, _)| names_file(key));
    let shown: Vec<String> = (paths.into_iter().chain(rest))
        .map(|(key, value)| format!("{}:{value}", json!(key)))
        .collect();
    let shown = format!("{{{}}}", shown.join(","));
    format!("{tool}: {}", truncated(&shown, 400, "..."))
}

/// Whether allowing one request for the session allows all of them (TypeScript
/// `approvalSessionGrantWidensSessionPolicy`).
pub(crate) fn widens_session(request_type: &str) -> bool {
    matches!(
        request_kind(request_type),
        "command" | "file-read" | "file-change"
    )
}

/// The summary of an `approval.requested` activity.
pub(crate) fn approval_summary(request_type: &str) -> &'static str {
    match request_kind(request_type) {
        "command" => "Command approval requested",
        "file-read" => "File-read approval requested",
        "file-change" => "File-change approval requested",
        "permissions" => "Permission approval requested",
        _ => "Tool approval requested",
    }
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn truncated(value: &str, limit: usize, suffix: &str) -> String {
    if value.chars().count() <= limit {
        return value.to_string();
    }
    let kept = limit.saturating_sub(suffix.chars().count());
    format!("{}{suffix}", value.chars().take(kept).collect::<String>())
}

/// What a Codex approval asks for, in one string.
pub(crate) fn codex_request_detail(params: &Value) -> Option<String> {
    ["command", "reason", "prompt", "message"]
        .iter()
        .find_map(|key| text(&params[*key]))
        .map(str::to_string)
}

/// What an ACP permission request asks for: its command, else the tool call's title, else the
/// request itself.
pub(crate) fn acp_request_detail(params: &Value) -> String {
    let call = &params["toolCall"];
    let input = &call["rawInput"];
    let command = ["command", "CommandLine", "cmd"].iter().find_map(|key| {
        let value = &input[*key];
        text(value).map(str::to_string).or_else(|| {
            let parts: Vec<&str> = value.as_array()?.iter().filter_map(Value::as_str).collect();
            (!parts.is_empty()).then(|| parts.join(" "))
        })
    });
    command
        .or_else(|| text(&call["title"]).map(str::to_string))
        .unwrap_or_else(|| truncated(&params.to_string(), MAX_DETAIL_CHARS, ""))
}

/// The parameters of an MCP tool call as the name and value rows of an approval card, with
/// credentials removed: these rows are stored and replayed.
fn tool_params_display(params: &Value) -> Option<Value> {
    let rows: Vec<Value> = match params.pointer("/_meta/tool_params_display") {
        Some(Value::Array(rows)) => rows.clone(),
        _ => params["input"]
            .as_object()
            .filter(|input| !input.is_empty())?
            .iter()
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect(),
    };
    let rows = rows.iter().take(MAX_DISPLAYED_PARAMS).map(|row| {
        let name = row["name"].as_str().unwrap_or("argument");
        let label = row["display_name"].as_str();
        // One object keyed by the names, so a sensitive name hides its value too.
        let shown = |key: &str| {
            let wrapped = Value::Object(Map::from_iter([(key.to_string(), row["value"].clone())]));
            crate::thread_diagnostics::sanitize_diagnostic_value(&wrapped)[key].clone()
        };
        let mut value = shown(name);
        if let Some(label) = label {
            let by_label = shown(label);
            if by_label == json!("[redacted]") {
                value = by_label;
            }
        }
        let value = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_string);
        let mut out = json!({
            "name": truncated(name, 128, "... [truncated]"),
            "value": truncated(&value, 900, "... [truncated]"),
        });
        if let Some(label) = label {
            out["display_name"] = json!(truncated(label, 128, "... [truncated]"));
        }
        out
    });
    Some(Value::Array(rows.collect()))
}

/// The `approval.requested` payload.
pub(crate) fn approval_requested(
    request_id: &str,
    request_type: &str,
    detail: Option<&str>,
    params: &Value,
) -> Value {
    let mut payload = json!({
        "requestId": request_id,
        "requestKind": request_kind(request_type),
        "requestType": request_type,
    });
    if let Some(detail) = detail {
        payload["detail"] = json!(truncated(detail, MAX_DETAIL_CHARS, "..."));
    }
    if params["sessionApprovalAvailable"].is_boolean() {
        payload["sessionApprovalAvailable"] = params["sessionApprovalAvailable"].clone();
    }
    match request_type {
        "permissions_approval" => {
            if let Some(profile) = params["permissions"].as_object().filter(|p| !p.is_empty()) {
                payload["permissionProfile"] = json!(profile);
            }
        }
        "tool_approval" => {
            if let Some(title) = text(&params["_meta"]["tool_title"]) {
                payload["title"] = json!(truncated(title, 128, "... [truncated]"));
            }
            let name = text(&params["_meta"]["tool_name"]).or_else(|| text(&params["toolName"]));
            if let Some(name) = name {
                payload["toolName"] = json!(name);
            }
            if let Some(rows) = tool_params_display(params) {
                payload["toolParamsDisplay"] = rows;
            }
            // The composer offers "Always allow this session" unless told otherwise.
            if is_mcp_tool_approval(params) && !persists_for_session(params) {
                payload["sessionApprovalAvailable"] = json!(false);
            }
        }
        _ => {}
    }
    payload
}

/// The `approval.resolved` payload.
pub(crate) fn approval_resolved(request_id: &str, request_type: &str, decision: &str) -> Value {
    json!({
        "requestId": request_id,
        "requestKind": request_kind(request_type),
        "requestType": request_type,
        "decision": decision,
    })
}

/// Whether an elicitation asks to run an MCP tool, the only kind the approval card can show.
pub(crate) fn is_mcp_tool_approval(params: &Value) -> bool {
    params["_meta"]["codex_approval_kind"] == "mcp_tool_call"
}

/// Which of Saint's own gateway tools a turn runs without asking. The gateway checks each call.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum SaintTools {
    Ask,
    /// A turn an automation started: nobody may be there to approve what its prompt demands.
    /// Both tools write only to the automation that owns the turn.
    AutomationRun,
    /// A turn that asked for Computer. The gateway asks for those tools itself, once per turn.
    Computer,
    /// The coordinator of an active group.
    All,
}

impl SaintTools {
    pub fn of(state: &AppState, thread_id: &str, turn_id: &str) -> Self {
        let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) else {
            return Self::Ask;
        };
        let coordinates = db.is_active_project_agent_coordinator(thread_id);
        if coordinates.unwrap_or(false) {
            return Self::All;
        }
        let run = db.active_automation_run_for_thread(thread_id);
        let asked = db.turn_pending_message_id(thread_id, turn_id);
        match (run, asked) {
            (Ok(Some(run)), Ok(Some(Some(message)))) if run["messageId"] == message.as_str() => {
                Self::AutomationRun
            }
            _ if state.computer.is_on(thread_id, Some(turn_id)) => Self::Computer,
            _ => Self::Ask,
        }
    }

    /// `tool` is the gateway's own name of it.
    pub fn allow(self, tool: &str) -> bool {
        match self {
            Self::Ask => false,
            Self::AutomationRun => matches!(
                tool,
                "saint_update_automation_memory" | "saint_report_automation_result"
            ),
            Self::Computer => crate::agent_gateway::is_computer_tool(tool),
            Self::All => is_saint_tool(tool),
        }
    }
}

/// The gateway tool of Saint an approval asks to run. Codex builds that leave the tool name
/// out still send the generated message.
pub(crate) fn saint_tool_of_approval<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    if method != ELICITATION || !is_mcp_tool_approval(params) || params["serverName"] != "saint" {
        return None;
    }
    let message = params["message"].as_str().unwrap_or_default();
    let name = text(&params["_meta"]["tool_name"]).or_else(|| {
        message
            .strip_prefix("Allow the saint MCP server to run tool \"")?
            .strip_suffix("\"?")
    });
    name.filter(|name| is_saint_tool(name))
}

fn is_saint_tool(name: &str) -> bool {
    let own =
        name.starts_with("saint_") && name.chars().all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_'));
    own || crate::agent_gateway::is_computer_tool(name)
}

/// The same for an ACP permission request, whose title is only text for people: the tool's own
/// name decides, and a shell command is never one.
pub(crate) fn saint_tool_of_acp(params: &Value) -> Option<String> {
    let call = &params["toolCall"];
    let named = |fields: &Value| {
        let keys = ["_toolName", "toolName", "tool_name"];
        keys.iter()
            .find_map(|key| text(&fields[*key]).map(str::to_lowercase))
    };
    let name = named(&call["rawInput"]).or_else(|| named(&call["metadata"]));
    let name = name.filter(|_| call["kind"] != "execute")?;
    let name = name.strip_prefix("mcp__saint__").unwrap_or(&name);
    is_saint_tool(name).then(|| name.to_string())
}

fn persists_for_session(params: &Value) -> bool {
    match &params["_meta"]["persist"] {
        Value::Array(values) => values.contains(&json!("session")),
        value => value == "session",
    }
}

/// Codex's result for an answered approval (TypeScript `resolveApprovalRequest`).
pub(crate) fn codex_approval_result(method: &str, params: &Value, decision: &str) -> Value {
    let accepted = matches!(decision, "accept" | "acceptForSession");
    let for_session = decision == "acceptForSession";
    match method {
        PERMISSIONS => {
            let mut granted = Map::new();
            if accepted {
                for key in ["network", "fileSystem"] {
                    if let Some(value) = params["permissions"].get(key).filter(|v| !v.is_null()) {
                        granted.insert(key.to_string(), value.clone());
                    }
                }
            }
            json!({ "permissions": granted, "scope": if for_session { "session" } else { "turn" } })
        }
        ELICITATION => json!({
            "action": if accepted { "accept" } else { decision },
            "content": null,
            "_meta": (for_session && persists_for_session(params))
                .then(|| json!({ "persist": "session" })),
        }),
        _ => json!({ "decision": decision }),
    }
}

/// The questions of a Codex `requestUserInput` the web can show (TypeScript
/// `parseCodexUserInputQuestions`): a question without options is a free-text prompt, and an
/// option without a description repeats its label. `None` when nothing can be shown.
pub(crate) fn codex_questions(params: &Value) -> Option<Value> {
    let questions: Vec<Value> = params["questions"]
        .as_array()?
        .iter()
        .filter_map(|question| {
            let options: Vec<Value> = question["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|option| {
                    let label = text(&option["label"])?;
                    let description = text(&option["description"]).unwrap_or(label);
                    Some(json!({ "label": label, "description": description }))
                })
                .collect();
            let mut out = json!({
                "id": text(&question["id"])?,
                "header": text(&question["header"])?,
                "question": text(&question["question"])?,
                "options": options,
            });
            if question["multiSelect"] == true {
                out["multiSelect"] = json!(true);
            }
            Some(out)
        })
        .collect();
    (!questions.is_empty()).then_some(Value::Array(questions))
}

/// The `user-input.resolved` payload of answers in Codex's `{ id: { answers: [..] } }` form.
pub(crate) fn user_input_resolved(request_id: &str, answers: &Value) -> Value {
    let answers: Map<String, Value> = answers
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(id, answer)| {
            let values = answer["answers"].as_array()?;
            Some((
                id.clone(),
                match values.as_slice() {
                    [only] => only.clone(),
                    _ => json!(values),
                },
            ))
        })
        .collect();
    json!({ "requestId": request_id, "answers": answers })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_write_still_names_its_file() {
        let input = json!({ "content": "x".repeat(900), "file_path": "/repo/a.md" });
        let detail = claude_request_detail("Write", &input);
        assert!(detail.starts_with(r#"Write: {"file_path":"/repo/a.md","content":"xx"#));
        assert!(detail.ends_with("..."));
        let short = json!({ "pattern": "a\"b", "path": "/repo" });
        let detail = claude_request_detail("Grep", &short);
        let shown = detail.strip_prefix("Grep: ").unwrap();
        assert_eq!(serde_json::from_str::<Value>(shown).unwrap(), short);
    }

    #[test]
    fn only_a_saint_tool_is_a_saint_tool_approval() {
        let ask = |server: &str, message: &str| {
            let params = json!({ "serverName": server, "message": message,
                "_meta": { "codex_approval_kind": "mcp_tool_call" } });
            saint_tool_of_approval(ELICITATION, &params).is_some()
        };
        let run = |tool: &str| format!("Allow the saint MCP server to run tool \"{tool}\"?");
        assert!(ask("saint", &run("saint_list_threads")));
        assert!(!ask("other", &run("saint_list_threads")));
        assert!(!ask("saint", &run("saint_x\"? or \"y")));
        assert!(!ask("saint", "Allow saint_list_threads"));
    }

    #[test]
    fn an_automation_run_only_skips_the_approval_of_its_own_two_tools() {
        let run = SaintTools::AutomationRun;
        assert!(run.allow("saint_update_automation_memory"));
        assert!(run.allow("saint_report_automation_result"));
        assert!(!run.allow("saint_create_automation") && !run.allow("saint_send_message"));
        assert!(!SaintTools::Ask.allow("saint_report_automation_result"));
        assert!(SaintTools::All.allow("saint_e2e_review"));
        assert!(SaintTools::All.allow("saint_list_threads") && !SaintTools::All.allow("bash"));
    }

    #[test]
    fn codex_approvals_carry_the_kind_the_web_needs() {
        let command = json!({ "command": "ls -la", "reason": "list" });
        let detail = codex_request_detail(&command);
        assert_eq!(
            approval_requested(
                "r",
                codex_request_type("item/commandExecution/requestApproval"),
                detail.as_deref(),
                &command
            ),
            json!({ "requestId": "r", "requestKind": "command",
                "requestType": "command_execution_approval", "detail": "ls -la" })
        );
        let permissions =
            json!({ "reason": "net", "permissions": { "network": { "enabled": true } } });
        assert_eq!(
            approval_requested("r", "permissions_approval", Some("net"), &permissions)
                ["permissionProfile"],
            json!({ "network": { "enabled": true } })
        );
        for (method, kind) in [
            ("item/fileRead/requestApproval", "file-read"),
            ("item/fileChange/requestApproval", "file-change"),
            (ELICITATION, "tool"),
        ] {
            let payload = approval_requested("r", codex_request_type(method), None, &json!({}));
            assert_eq!(payload["requestKind"], kind);
        }
    }

    #[test]
    fn mcp_approvals_show_their_parameters_without_credentials() {
        let params = json!({ "message": "Allow?", "_meta": {
            "codex_approval_kind": "mcp_tool_call", "tool_name": "send", "tool_title": "Send",
            "tool_params_display": [
                { "name": "to", "display_name": "To", "value": "team" },
                { "name": "apiKey", "value": "sk-live" },
                { "name": "count", "value": 3 },
            ] } });
        assert!(is_mcp_tool_approval(&params));
        let payload = approval_requested("r", "tool_approval", Some("Allow?"), &params);
        assert_eq!(payload["toolName"], "send");
        assert_eq!(payload["title"], "Send");
        assert_eq!(payload["sessionApprovalAvailable"], false);
        assert_eq!(
            payload["toolParamsDisplay"],
            json!([
                { "name": "to", "display_name": "To", "value": "team" },
                { "name": "apiKey", "value": "[redacted]" },
                { "name": "count", "value": "3" },
            ])
        );
    }

    #[test]
    fn acp_permissions_map_kinds_and_describe_the_call() {
        let params = json!({ "sessionId": "s", "toolCall": { "toolCallId": "c", "kind": "execute",
            "title": "Terminal", "rawInput": { "command": ["git", "status"] } } });
        let request_type = acp_request_type(params["toolCall"]["kind"].as_str());
        let detail = acp_request_detail(&params);
        let payload = approval_requested("r", request_type, Some(&detail), &params);
        assert_eq!(payload["requestKind"], "command");
        assert_eq!(payload["detail"], "git status");
        assert_eq!(acp_request_type(Some("think")), "tool_approval");
        assert_eq!(
            acp_request_detail(&json!({ "toolCall": { "title": " Edit a.rs " } })),
            "Edit a.rs"
        );
    }

    #[test]
    fn codex_results_follow_the_decision() {
        let asked =
            json!({ "permissions": { "network": { "enabled": true }, "fileSystem": null } });
        assert_eq!(
            codex_approval_result(PERMISSIONS, &asked, "acceptForSession"),
            json!({ "permissions": { "network": { "enabled": true } }, "scope": "session" })
        );
        assert_eq!(
            codex_approval_result(PERMISSIONS, &asked, "decline"),
            json!({ "permissions": {}, "scope": "turn" })
        );
        let lasting = json!({ "_meta": { "persist": ["session"] } });
        assert_eq!(
            codex_approval_result(ELICITATION, &lasting, "acceptForSession"),
            json!({ "action": "accept", "content": null, "_meta": { "persist": "session" } })
        );
        assert_eq!(
            codex_approval_result(ELICITATION, &json!({}), "cancel"),
            json!({ "action": "cancel", "content": null, "_meta": null })
        );
        assert_eq!(
            codex_approval_result("item/fileChange/requestApproval", &json!({}), "decline"),
            json!({ "decision": "decline" })
        );
    }

    #[test]
    fn questions_are_normalized_or_refused() {
        let params = json!({ "questions": [
            { "id": "q", "header": "H", "question": "Which?", "options": [{ "label": "A" }, {}], "multiSelect": true },
            { "id": "free", "header": "H", "question": "Name?", "options": null },
            { "id": "", "header": "H", "question": "?" },
        ] });
        assert_eq!(
            codex_questions(&params).unwrap(),
            json!([
                { "id": "q", "header": "H", "question": "Which?",
                  "options": [{ "label": "A", "description": "A" }], "multiSelect": true },
                { "id": "free", "header": "H", "question": "Name?", "options": [] },
            ])
        );
        assert_eq!(codex_questions(&json!({ "questions": [{}] })), None);
        assert_eq!(
            user_input_resolved(
                "r",
                &json!({ "a": { "answers": ["x"] }, "b": { "answers": ["x", "y"] } })
            ),
            json!({ "requestId": "r", "answers": { "a": "x", "b": ["x", "y"] } })
        );
    }
}
