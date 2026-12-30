//! Gateway tool groups that are not listed to every session (TypeScript `toolDisclosure.ts`
//! and the disclosure parts of `mcpTransport.ts` and `AgentGateway.hiddenToolGroups`). A
//! hidden tool stays callable through `saint_tool_call`, which runs it exactly like a direct
//! call, and `saint_tools` lists the groups and their schemas.

use std::collections::HashSet;

use serde_json::{json, Value};

use super::{GatewayCaller, GatewayTool};
use crate::AppState;

pub(crate) const SAINT_TOOLS_INDEX_TOOL: &str = "saint_tools";
pub(crate) const SAINT_TOOL_DISPATCH_TOOL: &str = "saint_tool_call";

const SAINT_TOOL_GROUPS: [&str; 11] = [
    "browser",
    "device",
    "automation",
    "kanban",
    "todo",
    "hub",
    "flow",
    "diagnostics",
    "debug",
    "visual",
    "e2e",
];

/// The groups there are tools for, where the desktop app's browser is or is not offered.
fn served_groups(browser: bool) -> Vec<&'static str> {
    SAINT_TOOL_GROUPS
        .into_iter()
        .filter(|group| browser || !matches!(*group, "browser" | "e2e"))
        .collect()
}

fn group_summary(group: &str) -> &'static str {
    match group {
        "browser" => {
            "Saint's shared in-app browser (browser_*): open, navigate, run page scripts, screenshot."
        }
        "device" => "iOS simulator control (device_*).",
        "automation" => "Create, update, list, view, and cancel Saint automations.",
        "kanban" => "Kanban board cards: read, create, move, edit, delete.",
        "todo" => "The user's Tasks list: add, list, edit to-dos.",
        "hub" => "Hub/project coordination: overview, tasks, documents, memory, library.",
        "flow" => "Saint flows: templates, start, status, handoff, and step messaging.",
        "diagnostics" => {
            "Thread activity, durable events, runtime events, and forensic diagnosis."
        }
        "debug" => "Live JavaScript/TypeScript DAP debug sessions.",
        "visual" => "saint_show_visual: render a chart, table, or comparison in the reply.",
        "e2e" => "saint_e2e_review: Saint's E2E testing workflow (explicit E2E requests only).",
        _ => "",
    }
}

/// TypeScript `saintToolGroupFor`: the hideable group of a tool, or `None` for core tools.
pub(super) fn group_for(name: &str) -> Option<&'static str> {
    const AUTOMATION: [&str; 5] = [
        "saint_create_automation",
        "saint_update_automation",
        "saint_list_automations",
        "saint_view_automation",
        "saint_cancel_automation",
    ];
    const FLOW: [&str; 10] = [
        "saint_flow_templates",
        "saint_flow_start",
        "saint_flow_status",
        "saint_flow_done",
        "saint_fork_continue",
        "saint_ask",
        "saint_tell",
        "saint_claim",
        "saint_reply",
        "saint_get",
    ];
    const DIAGNOSTICS: [&str; 4] = [
        "saint_read_thread_activity",
        "saint_read_thread_events",
        "saint_read_thread_runtime_events",
        "saint_diagnose_thread",
    ];
    let todo = matches!(
        name,
        "saint_create_todo"
            | "saint_create_todos"
            | "saint_list_todo"
            | "saint_list_todos"
            | "saint_update_todo"
            | "saint_update_todos"
    );
    Some(if name.starts_with("browser_") {
        "browser"
    } else if name.starts_with("device_") {
        "device"
    } else if AUTOMATION.contains(&name) {
        "automation"
    } else if name.contains("kanban") {
        "kanban"
    } else if todo {
        "todo"
    } else if name.starts_with("saint_project_") || name.starts_with("saint_hub_") {
        "hub"
    } else if FLOW.contains(&name) {
        "flow"
    } else if DIAGNOSTICS.contains(&name) {
        "diagnostics"
    } else if name.starts_with("saint_debug_") {
        "debug"
    } else if name == "saint_show_visual" {
        "visual"
    } else if name == "saint_e2e_review" {
        "e2e"
    } else {
        return None;
    })
}

/// Whether the caller runs a flow step.
pub(super) fn is_flow_step(state: &AppState, thread_id: &str) -> bool {
    crate::rpc::features::flow_node_for_thread(state, thread_id)
        .ok()
        .flatten()
        .is_some()
}

/// TypeScript `hiddenToolGroups`: every group, except `flow` for a flow step and `hub` for a
/// Hub coordinator, worker, or member.
pub(super) fn hidden_groups(state: &AppState, caller: &GatewayCaller) -> HashSet<&'static str> {
    let mut hidden: HashSet<&'static str> = SAINT_TOOL_GROUPS.into_iter().collect();
    if is_flow_step(state, &caller.thread_id) {
        hidden.remove("flow");
    }
    if matches!(
        super::hub_work::principal_for(state, &caller.thread_id),
        Ok(super::hub_work::Principal::Coordinator(_)
            | super::hub_work::Principal::Worker(_)
            | super::hub_work::Principal::GroupMember(_))
    ) {
        hidden.remove("hub");
    }
    hidden
}

pub(super) fn index_definition(browser: bool) -> Value {
    json!({
        "name": SAINT_TOOLS_INDEX_TOOL,
        "description": format!(
            "List Saint tools that are not loaded directly ({}). Without arguments returns each group and its tool names; with group returns each tool's exact description and input schema; with name returns one tool's. Call them with {SAINT_TOOL_DISPATCH_TOOL}.",
            served_groups(browser).join(", ")
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "group": { "type": "string", "enum": served_groups(browser), "description": "Group to describe." },
                "name": { "type": "string", "description": "Exact name of one tool to describe, instead of a group." },
            },
            "additionalProperties": false,
        },
        "annotations": {
            "title": "Saint tool index",
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false,
        },
    })
}

pub(super) fn dispatch_definition() -> Value {
    json!({
        "name": SAINT_TOOL_DISPATCH_TOOL,
        "description": format!(
            "Call a Saint tool listed by {SAINT_TOOLS_INDEX_TOOL}: pass its exact name and arguments matching its schema. Permissions, approvals, and active-turn checks are the same as a direct call."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": format!("Exact tool name from {SAINT_TOOLS_INDEX_TOOL}.") },
                "arguments": { "type": "object", "description": "Arguments matching that tool's input schema." },
            },
            "required": ["name"],
            "additionalProperties": false,
        },
        "annotations": {
            "title": "Saint tool call",
            "readOnlyHint": false,
            "destructiveHint": false,
            "idempotentHint": false,
            "openWorldHint": false,
        },
    })
}

fn text_result(value: &Value) -> Value {
    json!({ "content": [{ "type": "text", "text": value.to_string() }] })
}

fn error_result(text: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": true })
}

/// TypeScript `describeTools` over the caller's permitted tools.
pub(super) fn describe_tools(args: &Value, permitted: &[&GatewayTool]) -> Value {
    let in_group = |group: &'static str| {
        permitted
            .iter()
            .filter(move |tool| group_for(tool.name()) == Some(group))
    };
    let describe = |tool: &&GatewayTool| {
        json!({
            "name": tool.definition["name"],
            "description": tool.definition["description"],
            "inputSchema": tool.definition["inputSchema"],
        })
    };
    // A model that knows the tool but not its group gives the name, sometimes as the group.
    let name = ["name", "group"]
        .into_iter()
        .filter_map(|key| args.get(key).and_then(Value::as_str))
        .find(|value| known_group(value).is_none());
    if let Some(name) = name {
        let own = own_name(name);
        let full = format!("saint_{own}");
        let tool = permitted
            .iter()
            .find(|tool| tool.name() == own || tool.name() == full);
        if let Some(tool) = tool {
            let group = group_for(tool.name());
            let mut found = json!({ "group": group, "tools": [describe(tool)] });
            if group.is_none() {
                found["next"] = json!(DIRECT_CALL);
            }
            return text_result(&found);
        }
        if args.get("name").is_some_and(|value| value == name) {
            return error_result(&format!(
                "No Saint tool named \"{name}\" is available to this thread. Call {SAINT_TOOLS_INDEX_TOOL} without arguments for the list."
            ));
        }
    }
    let requested = args
        .get("group")
        .filter(|g| !g.is_null() && !g.as_str().is_some_and(|g| matches!(g.trim(), "" | "all" | "*")));
    let Some(requested) = requested else {
        let groups: Vec<Value> = SAINT_TOOL_GROUPS
            .into_iter()
            .filter_map(|group| {
                let tools: Vec<&str> = in_group(group).map(|tool| tool.name()).collect();
                (!tools.is_empty()).then(
                    || json!({ "group": group, "summary": group_summary(group), "tools": tools }),
                )
            })
            .collect();
        return text_result(&json!({
            "groups": groups,
            "next": format!("Call {SAINT_TOOLS_INDEX_TOOL} with {{group}} for exact schemas, then {SAINT_TOOL_DISPATCH_TOOL} {{name, arguments}}."),
        }));
    };
    let Some(group) = requested.as_str().and_then(known_group) else {
        // A subject whose tools are in no group, such as "threads".
        let subject = singular(requested.as_str().unwrap_or_default());
        let direct: Vec<&str> = permitted
            .iter()
            .map(|tool| tool.name())
            .filter(|name| group_for(name).is_none())
            .filter(|name| name.split('_').any(|word| singular(word) == subject))
            .collect();
        if !direct.is_empty() {
            return text_result(&json!({ "group": null, "tools": direct, "next": DIRECT_CALL }));
        }
        return error_result(&format!(
            "Unknown group. Use one of: {}. To look up one tool, pass its exact name as \"name\". Tools for threads, projects, files, and code are in no group: call them directly.",
            served_groups(in_group("browser").next().is_some()).join(", ")
        ));
    };
    let tools: Vec<Value> = in_group(group).map(describe).collect();
    if tools.is_empty() {
        return error_result(&format!(
            "This thread has no \"{group}\" tools here. Do not retry."
        ));
    }
    text_result(&json!({ "group": group, "tools": tools }))
}

const DIRECT_CALL: &str = "In no group: call it directly by name, without saint_tool_call.";

fn singular(word: &str) -> String {
    let word = word.trim().to_lowercase();
    word.strip_suffix('s').map(str::to_string).unwrap_or(word)
}

/// The group a model means, also written as a plural ("todos").
fn known_group(requested: &str) -> Option<&'static str> {
    let wanted = singular(requested);
    SAINT_TOOL_GROUPS
        .into_iter()
        .find(|known| singular(known) == wanted)
}

/// The tool a model means when it writes the name its own client shows: Claude and Codex put
/// `mcp__saint__` in front, OpenCode `saint_`.
fn own_name(name: &str) -> &str {
    let name = name.trim();
    if let Some(own) = name.strip_prefix("mcp__saint__") {
        return own;
    }
    name.strip_prefix("saint_")
        .filter(|own| ["saint_", "browser_", "device_"].iter().any(|p| own.starts_with(p)))
        .unwrap_or(name)
}

/// TypeScript's `saint_tool_call` checks: the inner tool name and arguments, or the error
/// result to answer with.
pub(crate) fn unwrap_dispatch(args: &Value) -> Result<(String, Value), Value> {
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .map(own_name)
        .filter(|name| {
            !name.is_empty() && *name != SAINT_TOOLS_INDEX_TOOL && *name != SAINT_TOOL_DISPATCH_TOOL
        })
        .ok_or_else(|| {
            error_result(&format!(
                "{SAINT_TOOL_DISPATCH_TOOL} needs \"name\": an exact tool name from {SAINT_TOOLS_INDEX_TOOL}."
            ))
        })?;
    let arguments = match args.get("arguments") {
        None => json!({}),
        Some(value) if value.is_object() => value.clone(),
        Some(_) => {
            return Err(error_result(&format!(
                "{SAINT_TOOL_DISPATCH_TOOL} \"arguments\" must be an object."
            )))
        }
    };
    Ok((name.to_string(), arguments))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_near_miss_finds_the_group_or_the_tool() {
        let every: Vec<&GatewayTool> = super::super::tools().iter().collect();
        let ask = |args: Value| {
            let result = describe_tools(&args, &every);
            let text = result["content"][0]["text"].as_str().unwrap().to_string();
            (result["isError"] == true, text)
        };
        let answer = |group: &str| {
            let (failed, text) = ask(json!({ "group": group }));
            assert!(!failed, "{group}: {text}");
            serde_json::from_str::<Value>(&text).unwrap()
        };
        // What models sent and got "Unknown group" for.
        for (sent, group) in [
            ("todos", "todo"),
            ("automations", "automation"),
            ("Flows", "flow"),
            ("diagnostic", "diagnostics"),
        ] {
            let found = answer(sent);
            assert_eq!(found["group"], group);
            assert_eq!(found, answer(group));
        }
        for (sent, group, tool) in [
            ("flow_templates", "flow", "saint_flow_templates"),
            ("diagnose_thread", "diagnostics", "saint_diagnose_thread"),
            ("show_visual", "visual", "saint_show_visual"),
            ("e2e_review", "e2e", "saint_e2e_review"),
        ] {
            let found = answer(sent);
            assert_eq!(found["group"], group);
            assert_eq!(found["tools"][0]["name"], tool);
            assert_eq!(found["tools"].as_array().unwrap().len(), 1);
        }
        assert_eq!(answer("all"), serde_json::from_str::<Value>(&ask(json!({})).1).unwrap());

        // Tools in no group: said to be called directly.
        let one = answer("saint_list_threads");
        assert_eq!((&one["group"], &one["next"]), (&Value::Null, &json!(DIRECT_CALL)));
        assert_eq!(one["tools"][0]["name"], "saint_list_threads");
        let threads = answer("threads");
        assert_eq!(threads["next"], DIRECT_CALL);
        let names = threads["tools"].as_array().unwrap();
        assert!(names.contains(&json!("saint_list_threads")) && names.contains(&json!("saint_create_thread")));
        assert!(!names.contains(&json!("saint_diagnose_thread")));

        let (failed, text) = ask(json!({ "group": "nonsense" }));
        assert!(failed && text.starts_with("Unknown group."), "{text}");
        assert!(ask(json!({ "name": "nonsense" })).0);
        assert!(ask(json!({ "group": "" , "name": "nonsense" })).0);
    }

    #[test]
    fn groups_match_typescript() {
        let cases = [
            ("browser_open", Some("browser")),
            ("saint_create_automation", Some("automation")),
            ("saint_report_automation_result", None),
            ("saint_move_kanban_card", Some("kanban")),
            ("saint_list_todos", Some("todo")),
            ("saint_project_remember", Some("hub")),
            ("saint_hub_list_work", Some("hub")),
            ("saint_fork_continue", Some("flow")),
            ("saint_diagnose_thread", Some("diagnostics")),
            ("saint_debug_start", Some("debug")),
            ("saint_show_visual", Some("visual")),
            ("saint_lsp_diagnostics", None),
            ("saint_create_threads", None),
        ];
        for (name, group) in cases {
            assert_eq!(group_for(name), group, "{name}");
        }
        assert!(unwrap_dispatch(&json!({"name": "saint_tools"})).is_err());
        for (written, own) in [
            ("mcp__saint__saint_list_threads", "saint_list_threads"),
            ("mcp__saint__browser_open", "browser_open"),
            ("saint_saint_list_threads", "saint_list_threads"),
            ("saint_browser_open", "browser_open"),
            ("saint_list_threads", "saint_list_threads"),
        ] {
            let called = unwrap_dispatch(&json!({ "name": written })).unwrap();
            assert_eq!(called.0, own);
        }
        assert!(unwrap_dispatch(&json!({"name": "mcp__saint__saint_tool_call"})).is_err());
        assert!(unwrap_dispatch(&json!({"name": "x", "arguments": []})).is_err());
        assert_eq!(
            unwrap_dispatch(&json!({"name": "x"})).unwrap(),
            ("x".to_string(), json!({}))
        );
    }
}
