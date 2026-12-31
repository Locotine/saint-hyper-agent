//! What every session pays before the user's first word: Saint's instructions and the list of
//! its tools. A change that makes them grow has to raise a limit here, on purpose.

use serde_json::Value;

use super::{tool_disclosure, tools, PROVIDER_SESSION_CAPABILITIES};
use crate::harness_policy::{
    claude_system_prompt_append, codex_harness_instructions, HarnessCapabilities,
};

const CLAUDE_INSTRUCTIONS: usize = 5_600;
const CODEX_INSTRUCTIONS: usize = 5_600;
const TOOL_LIST: usize = 39_800;

#[test]
fn a_session_starts_within_its_budget() {
    let everything = HarnessCapabilities {
        gateway_control: true,
        workspace_write: true,
        browser: true,
        shell: true,
        outside_files: true,
        reply: true,
    };
    // An ordinary chat with full access, without Computer.
    let mut listed: Vec<Value> = tools()
        .iter()
        .filter(|tool| {
            let needs = tool.required_capability.as_str();
            needs == "workspace:write" || PROVIDER_SESSION_CAPABILITIES.contains(&needs)
        })
        .filter(|tool| tool_disclosure::group_for(tool.name()).is_none())
        .map(|tool| tool.definition.clone())
        .collect();
    listed.push(tool_disclosure::index_definition(true));
    listed.push(tool_disclosure::dispatch_definition());

    let grown: Vec<String> = [
        (
            "Claude's instructions",
            claude_system_prompt_append(everything).len(),
            CLAUDE_INSTRUCTIONS,
        ),
        (
            "Codex's instructions",
            codex_harness_instructions(everything).len(),
            CODEX_INSTRUCTIONS,
        ),
        (
            "the tool list",
            Value::from(listed).to_string().len(),
            TOOL_LIST,
        ),
    ]
    .into_iter()
    .filter(|(_, bytes, limit)| bytes > limit)
    .map(|(what, bytes, limit)| format!("{what}: {bytes} bytes, at most {limit}"))
    .collect();
    assert!(grown.is_empty(), "{grown:#?}");
}
