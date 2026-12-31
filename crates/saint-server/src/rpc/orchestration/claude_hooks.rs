//! The hooks Saint registers with a Claude process, and the answers to them.

use serde_json::{json, Value};

use crate::agent_gateway::{claude_rules, shell_tool, GatewayCaller};

use super::{
    batch_reply, claude_live::ClaudeWork, claude_requests::success, shell_output, stopped_calls,
    subagent_effort, LiveTurnRequest,
};

const OWN_SHELL: &str = "saint-own-shell";

/// Registers the hooks. A new process gets this line before its first message. `saint_tools`
/// says whether the process has Saint's tools, which the shell hook points to.
pub(super) fn register_line(saint_tools: bool) -> String {
    let mut hooks = json!({
        "PreToolUse": [subagent_effort::registration()],
        "UserPromptSubmit": [stopped_calls::registration()],
    });
    if saint_tools {
        let own_shell = json!({ "matcher": "Bash", "hookCallbackIds": [OWN_SHELL] });
        hooks["PreToolUse"].as_array_mut().expect("just built").push(own_shell);
        hooks["PostToolUse"] = json!([shell_output::registration(), batch_reply::registration()]);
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
        stopped_calls::HOOK => stopped_calls::respond(req, request),
        OWN_SHELL => own_shell(req, request),
        shell_output::HOOK => shell_output::respond(req, request),
        batch_reply::HOOK if claude_rules::of(&req.state, &req.thread_id).stop => json!({}),
        batch_reply::HOOK => work.reply.as_deref_mut().map_or(json!({}), |reply| reply.respond(request)),
        _ => return None,
    };
    Some(success(&line["request_id"], response))
}

/// Sends a command Claude wants to wait for to `saint_shell`, where that is offered. Bash is left
/// for the background, and to agents that do not have Saint's tools.
fn own_shell(req: &LiveTurnRequest, request: &Value) -> Value {
    let hook = &request["input"];
    let caller = GatewayCaller {
        thread_id: req.thread_id.clone(),
        turn_id: Some(req.turn_id.clone()),
        workspace_write: req.runtime_mode == "full-access" && req.interaction_mode != "plan",
        background_turn: None,
    };
    let agent = (!hook["agent_id"].is_null()).then(|| hook["agent_type"].as_str().unwrap_or_default());
    if hook["tool_input"]["run_in_background"] == true
        || !shell_output::has_saint_tools(agent)
        || !shell_tool::offered(&req.state, &caller)
    {
        return json!({});
    }
    json!({ "hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "deny",
        "permissionDecisionReason": "Saint runs commands with mcp__saint__saint_shell: call it with this same `command`, alone or with other calls in a saint_batch. Bash is only for run_in_background: true.",
    } })
}
