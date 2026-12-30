//! Flow tools (TypeScript `agentGateway/flowTools.ts`): an agent starts a flow from a template
//! or a spec, reads a flow's state, hands its step off to the next ones, and moves itself into
//! a clean session. Children run with at most the caller's capabilities, and nesting is
//! bounded.

use std::sync::Arc;

use serde_json::{json, Value};

use super::tool_input::read_string;
use super::{GatewayCaller, GatewayTool, ToolFailure};
use crate::rpc::features::{self, FlowOrigin, FLOW_MAX_NESTING_DEPTH};
use crate::rpc_ws::RpcError;
use crate::AppState;

const DEFINITIONS: &str = include_str!("flow_tools.json");

type ToolResult = Result<Value, ToolFailure>;

pub(super) fn tools() -> Vec<GatewayTool> {
    super::load_tools(DEFINITIONS, super::ToolGroup::Flow)
}

fn rpc_failure(error: RpcError) -> ToolFailure {
    ToolFailure::Text(error.message)
}

pub(super) async fn call(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> ToolResult {
    match name {
        "saint_flow_templates" => Ok(features::flow_templates_for_agent()),
        "saint_flow_start" => start(state, caller, args).await,
        "saint_flow_status" => status(state, caller, args),
        "saint_flow_done" => done(state, caller, args).await,
        "saint_fork_continue" => fork_continue(state, caller, args).await,
        _ => Err(format!("Unknown tool \"{name}\".").into()),
    }
}

/// TypeScript `flowStatusForAgent`: what runs, what waits, why, and the gate evidence handle.
pub(crate) fn flow_status_for_agent(run: &Value, nodes: &[Value]) -> Value {
    let spec_nodes = run["spec"]["nodes"].as_array().cloned().unwrap_or_default();
    let nodes: Vec<Value> = nodes
        .iter()
        .map(|node| {
            let mut entry = json!({ "id": node["nodeId"] });
            if let Some(role) = spec_nodes
                .iter()
                .find(|spec| spec["id"] == node["nodeId"])
                .and_then(|spec| spec.get("role"))
            {
                entry["role"] = role.clone();
            }
            entry["status"] = node["status"].clone();
            entry["attempts"] = node["attempts"].clone();
            if is_set(&node["statusReason"]) {
                entry["reason"] = node["statusReason"].clone();
            }
            if is_set(&node["threadId"]) {
                entry["threadId"] = node["threadId"].clone();
            }
            if let Some(gate) = node["lastGate"].as_object() {
                entry["gate"] = json!({
                    "id": gate.get("gateId"),
                    "passed": gate.get("passed"),
                    "exitCode": gate.get("exitCode"),
                    "evidence": gate.get("evidence"),
                });
            }
            entry["hasHandoff"] = json!(!node["handoff"].is_null());
            entry
        })
        .collect();
    let mut status = json!({
        "flowId": run["id"],
        "name": run["spec"]["name"],
        "status": run["status"],
    });
    if is_set(&run["statusReason"]) {
        status["reason"] = run["statusReason"].clone();
    }
    status["nodes"] = json!(nodes);
    status
}

/// A JavaScript-truthy string, as TypeScript's `...(x ? { x } : {})` spreads test it.
fn is_set(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.is_empty())
}

async fn start(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let template = read_string(args, "template", false)?;
    let goal = read_string(args, "goal", false)?;
    let gate_cmd = read_string(args, "gateCmd", false)?;
    let spec = read_string(args, "spec", false)?;
    let shell = super::require_thread_shell(state, &caller.thread_id)?;
    let mut payload = json!({
        "projectId": shell["projectId"],
        "modelSelection": shell["modelSelection"],
        "runtimeMode": shell["runtimeMode"],
    });
    if let Some(spec) = spec {
        if template.is_some() {
            return Err("Pass either template or spec, not both.".into());
        }
        payload["spec"] = json!(spec);
    } else {
        let known = template.as_deref().is_some_and(|id| {
            features::flow_templates_for_agent()["templates"]
                .as_array()
                .is_some_and(|all| all.iter().any(|t| t["id"] == id))
        });
        let (true, Some(goal)) = (known, goal) else {
            return Err("Pass template and goal, or a spec.".into());
        };
        payload["template"] = json!(template);
        payload["goal"] = json!(goal);
        if let Some(gate_cmd) = gate_cmd {
            payload["gateCmd"] = json!(gate_cmd);
        }
    }
    // A thread a step created through the gateway belongs to that step's flow, so nesting
    // through child threads counts toward the depth limit too.
    let mut parent = None;
    let mut current = Some(shell);
    let mut visited = std::collections::HashSet::new();
    while let Some(thread) = current.take() {
        let id = thread["id"].as_str().unwrap_or_default().to_string();
        if !visited.insert(id.clone()) {
            break;
        }
        parent = features::flow_node_for_thread(state, &id).map_err(rpc_failure)?;
        if parent.is_some() {
            break;
        }
        current = thread["sourceThreadId"]
            .as_str()
            .and_then(|source| super::require_thread_shell(state, source).ok());
    }
    let nesting_depth = parent.map_or(0, |(run, _)| run["nestingDepth"].as_u64().unwrap_or(0) + 1);
    if nesting_depth > FLOW_MAX_NESTING_DEPTH {
        return Err(format!(
            "Flows nest at most {FLOW_MAX_NESTING_DEPTH} levels; this step cannot start another flow."
        )
        .into());
    }
    // The children of the deepest allowed flow cannot start flows themselves.
    let ceiling = super::caller_capabilities(state, caller)
        .into_iter()
        .filter(|cap| *cap != "flow:write" || nesting_depth < FLOW_MAX_NESTING_DEPTH)
        .map(ToString::to_string)
        .collect();
    let origin = FlowOrigin {
        started_by: format!("thread:{}", caller.thread_id),
        capability_ceiling: Some(ceiling),
        nesting_depth,
    };
    let view = features::start_flow_as(state, &payload, &origin)
        .await
        .map_err(rpc_failure)?;
    Ok(flow_status_for_agent(
        &view["run"],
        view["nodes"].as_array().map_or(&[], Vec::as_slice),
    ))
}

fn status(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let flow_id = match read_string(args, "flowId", false)? {
        Some(id) => id,
        None => features::flow_node_for_thread(state, &caller.thread_id)
            .map_err(rpc_failure)?
            .and_then(|(run, _)| run["id"].as_str().map(ToString::to_string))
            .ok_or_else(|| {
                ToolFailure::Text("Pass flowId; this thread is not a flow step.".into())
            })?,
    };
    let view = features::flow_view(state, &flow_id)
        .map_err(rpc_failure)?
        .ok_or_else(|| ToolFailure::Text(format!("Flow \"{flow_id}\" was not found.")))?;
    Ok(flow_status_for_agent(
        &view["run"],
        view["nodes"].as_array().map_or(&[], Vec::as_slice),
    ))
}

/// TypeScript `FlowHandoffV1` with `refs` and `openQuestions` defaulting to empty: trimmed,
/// non-empty strings within TypeScript's limits. Returns every problem, not just the first.
fn decode_handoff(args: &Value) -> Result<Value, Vec<String>> {
    let mut problems = Vec::new();
    let mut text = |key: &str, max: usize| -> Value {
        match args[key].as_str().map(str::trim) {
            None => {
                problems.push(format!("[\"{key}\"]: expected a non-empty string"));
                Value::Null
            }
            Some("") => {
                problems.push(format!("[\"{key}\"]: expected a non-empty string"));
                Value::Null
            }
            Some(value) if value.chars().count() > max => {
                problems.push(format!("[\"{key}\"]: expected at most {max} characters"));
                Value::Null
            }
            Some(value) => json!(value),
        }
    };
    let target = text("target", 500);
    let change = text("change", 2_000);
    let constraints = text("constraints", 2_000);
    let acceptance = text("acceptance", 2_000);
    let mut list = |key: &str, min: usize, max: usize, required: bool| -> Value {
        let items = match &args[key] {
            Value::Null if !required => return json!([]),
            Value::Array(items) => items,
            _ => {
                problems.push(format!(
                    "[\"{key}\"]: expected an array of non-empty strings"
                ));
                return Value::Null;
            }
        };
        let trimmed: Vec<&str> = items
            .iter()
            .filter_map(|i| i.as_str().map(str::trim))
            .collect();
        if trimmed.len() != items.len() || trimmed.iter().any(|t| t.is_empty()) {
            problems.push(format!(
                "[\"{key}\"]: expected an array of non-empty strings"
            ));
        } else if items.len() < min {
            problems.push(format!("[\"{key}\"]: expected at least {min} item(s)"));
        } else if items.len() > max {
            problems.push(format!("[\"{key}\"]: expected at most {max} items"));
        }
        json!(trimmed)
    };
    let ownership = list("ownership", 1, 64, true);
    let refs = list("refs", 0, 32, false);
    let open_questions = list("openQuestions", 0, 16, false);
    if !problems.is_empty() {
        return Err(problems);
    }
    Ok(json!({
        "target": target,
        "change": change,
        "constraints": constraints,
        "ownership": ownership,
        "acceptance": acceptance,
        "refs": refs,
        "openQuestions": open_questions,
    }))
}

async fn done(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let handoff = decode_handoff(args).map_err(|problems| {
        ToolFailure::Text(format!(
            "The handoff is incomplete; fix it and call saint_flow_done again:\n{}",
            problems.join("\n")
        ))
    })?;
    let node = features::submit_flow_handoff(state, &caller.thread_id, &handoff)
        .await
        .map_err(rpc_failure)?;
    Ok(json!({ "accepted": true, "node": node["nodeId"] }))
}

async fn fork_continue(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let reason = read_string(args, "reason", false)?.unwrap_or_else(|| "asked by the agent".into());
    let thread_id = caller.thread_id.as_str();
    if let Some((run, node)) =
        features::flow_node_for_thread(state, thread_id).map_err(rpc_failure)?
    {
        let flow_id = run["id"].as_str().unwrap_or_default();
        let node_id = node["nodeId"].as_str().unwrap_or_default();
        features::continue_flow_step(
            state,
            flow_id,
            node_id,
            &format!("thread:{thread_id}"),
            &reason,
        )
        .await
        .map_err(rpc_failure)?;
        return Ok(json!({ "continued": true, "flowId": flow_id, "node": node_id }));
    }
    let next = features::fork_continue_thread(state, thread_id, &reason)
        .await
        .map_err(rpc_failure)?;
    Ok(json!({ "continued": true, "threadId": next }))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::agent_gateway;
    use crate::rpc::features::tests::test_state;

    const MODEL: &str =
        r#"{"provider":"codex","model":"gpt-5.4","options":{"reasoningEffort":"medium"}}"#;
    pub(in crate::agent_gateway) const SPEC: &str = "version: flow-v1\nname: Demo\nnodes:\n  - id: plan\n    role: Planner\n    prompt: Plan it\n  - id: build\n    role: Builder\n    prompt: Build it\nedges:\n  - from: plan\n    to: build\n";

    /// Gives `thread_id` a running turn `turn_id`, creating the thread if it is missing.
    pub(in crate::agent_gateway) fn running(state: &Arc<AppState>, thread_id: &str, turn_id: &str) {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        let now = features::now_iso();
        if db.get_thread_shell_json(thread_id).unwrap().is_none() {
            db.upsert_thread(
                thread_id,
                "p-1",
                "Caller",
                MODEL,
                "approval-required",
                "default",
                None,
                None,
                "local",
                &now,
                &now,
            )
            .unwrap();
        }
        db.upsert_projection_turn(
            thread_id,
            turn_id,
            None,
            None,
            "running",
            &now,
            Some(&now),
            None,
            None,
            None,
            None,
            "[]",
        )
        .unwrap();
        db.update_thread_latest_turn(thread_id, Some(turn_id), &now)
            .unwrap();
    }

    pub(in crate::agent_gateway) async fn call_as(
        state: &Arc<AppState>,
        thread: &str,
        name: &str,
        args: Value,
    ) -> Value {
        let caller = GatewayCaller {
            thread_id: thread.into(),
            turn_id: Some(format!("{thread}:turn")),
            workspace_write: false,
            background_turn: None,
        };
        agent_gateway::call(state, Some(&caller), name, args)
            .await
            .expect("gateway tool")
    }

    pub(in crate::agent_gateway) fn text_of(result: &Value) -> String {
        result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    pub(in crate::agent_gateway) fn body_of(result: &Value) -> Value {
        assert_ne!(result["isError"], true, "{result}");
        serde_json::from_str(&text_of(result)).unwrap()
    }

    fn names(state: &Arc<AppState>, thread: &str) -> Vec<String> {
        let caller = GatewayCaller {
            thread_id: thread.into(),
            turn_id: None,
            workspace_write: false,
            background_turn: None,
        };
        agent_gateway::definitions(state, Some(&caller))
            .iter()
            .map(|d| d["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn an_agent_runs_nested_flows_hands_off_and_forks_like_typescript() {
        let (state, tmp) = test_state();
        let now = features::now_iso();
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .upsert_project(
                "p-1",
                "project",
                "Proj",
                tmp.to_str().unwrap(),
                None,
                "[]",
                false,
                None,
                &now,
                &now,
            )
            .unwrap();
        running(&state, "t-1", "t-1:turn");

        let templates = body_of(&call_as(&state, "t-1", "saint_flow_templates", json!({})).await);
        assert_eq!(templates["templates"].as_array().unwrap().len(), 5);
        assert_eq!(templates["templates"][1]["id"], "bugfix");
        let incomplete = call_as(
            &state,
            "t-1",
            "saint_flow_start",
            json!({ "template": "bugfix" }),
        )
        .await;
        assert_eq!(text_of(&incomplete), "Pass template and goal, or a spec.");
        let both = call_as(
            &state,
            "t-1",
            "saint_flow_start",
            json!({ "template": "bugfix", "spec": SPEC }),
        )
        .await;
        assert_eq!(text_of(&both), "Pass either template or spec, not both.");

        // Three levels: the deepest flow's steps may not start flows.
        let mut caller = "t-1".to_string();
        let mut flows = Vec::new();
        for depth in 0..=FLOW_MAX_NESTING_DEPTH {
            let started = body_of(
                &call_as(&state, &caller, "saint_flow_start", json!({ "spec": SPEC })).await,
            );
            assert_eq!(started["name"], "Demo");
            assert_eq!(started["status"], "running");
            let node = |id: &str| {
                started["nodes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|n| n["id"] == id)
                    .unwrap()
                    .clone()
            };
            let plan = node("plan");
            assert_eq!(plan["role"], "Planner");
            assert_eq!(plan["status"], "running");
            assert_eq!(plan["hasHandoff"], false);
            assert_eq!(node("build")["status"], "pending");
            let flow_id = started["flowId"].as_str().unwrap().to_string();
            let run = features::flow_view(&state, &flow_id).unwrap().unwrap()["run"].clone();
            assert_eq!(run["startedBy"], format!("thread:{caller}"));
            if depth == 0 {
                assert!(run.get("nestingDepth").is_none());
            } else {
                assert_eq!(run["nestingDepth"], depth);
            }
            let step = plan["threadId"].as_str().unwrap().to_string();
            running(&state, &step, &format!("{step}:turn"));
            let flow_write = names(&state, &step).contains(&"saint_flow_start".to_string());
            assert_eq!(flow_write, depth < FLOW_MAX_NESTING_DEPTH, "depth {depth}");
            flows.push((flow_id, step.clone()));
            caller = step;
        }
        let (deepest_flow, deepest_step) = flows.last().unwrap().clone();
        let refused = call_as(
            &state,
            &deepest_step,
            "saint_flow_start",
            json!({ "spec": SPEC }),
        )
        .await;
        assert_eq!(
            serde_json::from_str::<Value>(&text_of(&refused)).unwrap()["error"]["code"],
            "capability_denied"
        );

        // A step reads its own flow without naming it, and hands off once.
        let status = body_of(&call_as(&state, &deepest_step, "saint_flow_status", json!({})).await);
        assert_eq!(status["flowId"], deepest_flow.as_str());
        let not_a_step = call_as(&state, "t-1", "saint_flow_status", json!({})).await;
        assert_eq!(
            text_of(&not_a_step),
            "Pass flowId; this thread is not a flow step."
        );
        let missing = call_as(
            &state,
            "t-1",
            "saint_flow_status",
            json!({ "flowId": "nope" }),
        )
        .await;
        assert_eq!(text_of(&missing), "Flow \"nope\" was not found.");
        let bad = call_as(
            &state,
            &deepest_step,
            "saint_flow_done",
            json!({ "target": "x" }),
        )
        .await;
        assert!(text_of(&bad)
            .starts_with("The handoff is incomplete; fix it and call saint_flow_done again:\n"));
        let handoff = json!({
            "target": "src/a.rs",
            "change": "planned",
            "constraints": "none",
            "ownership": ["src/a.rs"],
            "acceptance": "tests pass",
        });
        let accepted =
            body_of(&call_as(&state, &deepest_step, "saint_flow_done", handoff.clone()).await);
        assert_eq!(accepted, json!({ "accepted": true, "node": "plan" }));
        let status = body_of(
            &call_as(
                &state,
                "t-1",
                "saint_flow_status",
                json!({ "flowId": deepest_flow }),
            )
            .await,
        );
        let plan = status["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["id"] == "plan")
            .unwrap();
        assert_eq!(plan["hasHandoff"], true);
        let outside = call_as(&state, "t-1", "saint_flow_done", handoff).await;
        assert_eq!(text_of(&outside), "This thread is not a flow node.");

        // Inside a flow, Fork & Continue moves the step into a clean session of the same step.
        let continued =
            body_of(&call_as(&state, &deepest_step, "saint_fork_continue", json!({})).await);
        assert_eq!(
            continued,
            json!({ "continued": true, "flowId": deepest_flow, "node": "plan" })
        );
        let view = features::flow_view(&state, &deepest_flow).unwrap().unwrap();
        let plan = view["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["nodeId"] == "plan")
            .unwrap();
        assert_ne!(plan["threadId"], deepest_step.as_str());

        // Outside a flow, Fork & Continue moves the thread into a clean one.
        let forked = body_of(&call_as(&state, "t-1", "saint_fork_continue", json!({})).await);
        let next = forked["threadId"].as_str().unwrap();
        assert!(next.starts_with("fc-") && next.len() == 35, "{next}");
        let shell = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .get_thread_shell_json(next)
            .unwrap()
            .expect("clean thread");
        assert_eq!(shell["creationSource"], "fork_continue");
        assert_eq!(shell["sourceThreadId"], "t-1");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn handoffs_are_trimmed_defaulted_and_bounded_like_typescript() {
        let handoff = decode_handoff(&json!({
            "target": " src/a.rs ",
            "change": "fixed",
            "constraints": "none",
            "ownership": [" src/a.rs "],
            "acceptance": "tests pass",
        }))
        .unwrap();
        assert_eq!(handoff["target"], "src/a.rs");
        assert_eq!(handoff["ownership"], json!(["src/a.rs"]));
        assert_eq!(handoff["refs"], json!([]));
        assert_eq!(handoff["openQuestions"], json!([]));

        let problems = decode_handoff(&json!({
            "target": "x".repeat(501),
            "change": "  ",
            "constraints": "c",
            "ownership": [],
            "acceptance": "a",
            "refs": ["ok", ""],
        }))
        .unwrap_err();
        assert_eq!(
            problems,
            [
                "[\"target\"]: expected at most 500 characters",
                "[\"change\"]: expected a non-empty string",
                "[\"ownership\"]: expected at least 1 item(s)",
                "[\"refs\"]: expected an array of non-empty strings",
            ]
        );
    }
}
