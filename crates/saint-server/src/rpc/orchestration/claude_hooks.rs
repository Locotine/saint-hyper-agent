//! The hooks Saint registers with a Claude process, and the answers to them.

use serde_json::{json, Value};

use super::{
    claude_live::ClaudeWork, claude_requests::success, shell_output, subagent_effort,
    LiveTurnRequest,
};

/// Registers the hooks. A new process gets this line before its first message. `saint_tools`
/// says whether the process has Saint's tools, which the shell hook points to.
pub(super) fn register_line(saint_tools: bool) -> String {
    let mut hooks = json!({ "PreToolUse": [subagent_effort::registration()] });
    if saint_tools {
        hooks["PostToolUse"] = json!([shell_output::registration()]);
    }
    let request = json!({ "subtype": "initialize", "hooks": hooks });
    let line = json!({ "type": "control_request", "request_id": "saint-hooks", "request": request });
    format!("{line}\n")
}

/// The answer to a line that asks one of the hooks, or `None` for any other line.
pub(super) fn answer(
    req: &LiveTurnRequest,
    work: &mut ClaudeWork<'_>,
    line: &Value,
) -> Option<String> {
    let request = &line["request"];
    if request["subtype"] != "hook_callback" {
        return None;
    }
    let response = match request["callback_id"].as_str()? {
        subagent_effort::HOOK => subagent_effort::respond(req, work, request),
        shell_output::HOOK => shell_output::respond(req, request),
        _ => return None,
    };
    Some(success(&line["request_id"], response))
}
