//! "Auto" effort for the subagents Claude launches. Claude gives a subagent the effort of the
//! whole session unless its launch names one, so Saint hooks the launch and names the level that
//! fits the subagent's own task, up to the level the user chose for the chat.

use serde_json::{json, Value};

use super::{
    claude_live::ClaudeWork, effort_router, emit_activity,
    native_subagents::is_claude_subagent_tool, LiveTurnRequest,
};

pub(super) const HOOK: &str = "saint-subagent-effort";

pub(super) fn registration() -> Value {
    json!({ "matcher": "Agent|Task", "hookCallbackIds": [HOOK] })
}

/// The answer to the hook's `request`. The launch's tool row shows the level it gets.
pub(super) fn respond(
    req: &LiveTurnRequest,
    work: &mut ClaudeWork<'_>,
    request: &Value,
) -> Value {
    let hook = &request["input"];
    let mut response = json!({});
    let chat_effort = req.model_selection["options"]["effort"].as_str();
    if let Some(effort) = effort_for(hook, chat_effort) {
        let mut input = hook["tool_input"].clone();
        input["effort"] = json!(effort);
        response["hookSpecificOutput"] =
            json!({ "hookEventName": "PreToolUse", "updatedInput": input });
        let call = request["tool_use_id"].as_str().unwrap_or_default();
        let row = work.calls.set_effort(call, effort);
        let row = row.map(|row| (req.thread_id.clone(), req.turn_id.clone(), row));
        if let Some((thread, turn, row)) = row.or_else(|| work.children.set_effort(call, effort)) {
            let (kind, summary) = (row.kind, &row.summary);
            emit_activity(&req.state, &thread, &turn, "tool", kind, summary, row.payload);
        }
    }
    response
}

/// The level for a launch that leaves it open. An agent the user defined keeps what its
/// definition says, and so do Saint's workers, which are named after their level. A chat on
/// "auto" sets no limit.
fn effort_for(hook: &Value, chat_effort: Option<&str>) -> Option<&'static str> {
    let input = &hook["tool_input"];
    let agent = input["subagent_type"].as_str().unwrap_or("general-purpose");
    if !is_claude_subagent_tool(hook["tool_name"].as_str()?) || !input["effort"].is_null() {
        return None;
    }
    let own_model = crate::harness_policy::claude_subagent_model(agent);
    let built_in = matches!(agent, "general-purpose" | "claude" | "Explore" | "Plan");
    if own_model.is_none() && !built_in {
        return None;
    }
    let model = input["model"].as_str().or(own_model).or_else(|| hook["model"].as_str());
    let task = input["prompt"].as_str().unwrap_or_default();
    let model = model.unwrap_or_default();
    effort_router::route_up_to("claudeAgent", model, task, false, chat_effort)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_gets_the_level_of_its_task() {
        let hard = "Audit the security architecture and refactor the concurrency across files";
        let level_in = |chat_effort: Option<&str>, input: Value| {
            let hook = json!({
                "tool_name": "Agent", "tool_input": input, "model": "claude-opus-5-5",
            });
            effort_for(&hook, chat_effort)
        };
        let level = |input: Value| level_in(None, input);
        assert_eq!(level(json!({ "prompt": "List the files" })), Some("low"));
        assert_eq!(level(json!({ "prompt": hard, "subagent_type": "Plan" })), Some("high"));
        assert_eq!(level(json!({ "prompt": hard, "subagent_type": "review" })), Some("high"));
        assert_eq!(level(json!({ "prompt": hard, "effort": "low" })), None);
        for agent in ["worker-low", "my-agent"] {
            assert_eq!(level(json!({ "prompt": hard, "subagent_type": agent })), None);
        }
        let other = json!({ "tool_name": "Bash", "tool_input": { "prompt": hard } });
        assert_eq!(effort_for(&other, None), None);
        // The chat's fixed level is the most a launch gets; "auto" and "max" set no limit.
        for (chat, expected) in [("low", "low"), ("medium", "medium"), ("auto", "high"), ("max", "high")] {
            assert_eq!(level_in(Some(chat), json!({ "prompt": hard })), Some(expected), "{chat}");
        }
        assert_eq!(level_in(Some("high"), json!({ "prompt": "List the files" })), Some("low"));
    }
}
