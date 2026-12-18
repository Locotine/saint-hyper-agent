//! Native RPC handlers for `terminal.*`, `todo.*`, `automation.*`, `flow.*`,
//! `ledger.*`, `sap.*`, `cyberSecurity.*`, and `projectAgent.*`.

use std::{path::Path, sync::Arc};

use chrono::Utc;
use saint_sqlite::repo_features::{AutomationCreateParams, AutomationUpdateParams};
use saint_terminal::TerminalOpenOptions;
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;

use crate::{
    AppState,
    rpc::{spawn_broadcast_stream, spawn_snapshot_broadcast_stream, validate_effort_value},
    rpc_ws::{RpcError, RpcOutcome, encode_chunk},
};

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn req_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::with_code(format!("Missing required field: {key}"), "INVALID_INPUT"))
}

fn flow_templates() -> Value {
    json!([
        {
            "id": "architect-coder-qa",
            "title": "Architect → Coder → QA → Security → Reviewer",
            "description": "Plan, build, verify, review for security, then a final review before merge.",
            "nodes": [
                { "id": "architect", "role": "Architect" },
                { "id": "coder", "role": "Coder" },
                { "id": "qa", "role": "QA" },
                { "id": "security", "role": "Security" },
                { "id": "reviewer", "role": "Reviewer" }
            ]
        },
        {
            "id": "bugfix",
            "title": "Bugfix",
            "description": "Reproduce with a failing test, fix the root cause, then verify.",
            "nodes": [
                { "id": "reproduce", "role": "Reproducer" },
                { "id": "fix", "role": "Fixer" },
                { "id": "verify", "role": "Verifier" }
            ]
        },
        {
            "id": "safe-refactor",
            "title": "Refactor safely",
            "description": "Pin behaviour with tests first, refactor, then prove nothing changed.",
            "nodes": [
                { "id": "pin", "role": "Test writer" },
                { "id": "refactor", "role": "Refactorer" }
            ]
        },
        {
            "id": "triage-issue",
            "title": "Triage an issue",
            "description": "Read an issue, reproduce or reject it, and propose the fix as a plan.",
            "nodes": [
                { "id": "triage", "role": "Triager" },
                { "id": "plan", "role": "Planner" }
            ]
        },
        {
            "id": "security-sweep",
            "title": "Security sweep",
            "description": "Scan for vulnerabilities in parallel areas, then consolidate findings.",
            "nodes": [
                { "id": "deps", "role": "Dependency auditor" },
                { "id": "code", "role": "Code auditor" },
                { "id": "report", "role": "Lead" }
            ]
        }
    ])
}

fn build_flow_spec_for_start(payload: &Value) -> Result<Value, RpcError> {
    if let Some(yaml) = payload
        .get("spec")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let parsed: Value = serde_yaml::from_str(yaml)
            .map_err(|e| RpcError::new(format!("FlowServiceError: Invalid YAML: {e}")))?;
        if parsed.get("version").and_then(Value::as_str) != Some("flow-v1") {
            return Err(RpcError::new("SchemaError: Expected \"flow-v1\" at [\"version\"]"));
        }
        if !parsed.get("nodes").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
            return Err(RpcError::new("SchemaError: Expected non-empty array at [\"nodes\"]"));
        }
        return Ok(parsed);
    }
    let template_id = payload
        .get("template")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("bugfix");
    let goal = payload
        .get("goal")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Execute flow");
    let templates = flow_templates();
    let tpl = templates
        .as_array()
        .and_then(|arr| arr.iter().find(|t| t["id"].as_str() == Some(template_id)))
        .or_else(|| templates.as_array().and_then(|arr| arr.first()))
        .cloned()
        .unwrap_or_else(|| json!({ "id": "custom", "title": "Flow", "nodes": [{ "id": "step", "role": "Agent" }] }));
    let raw_nodes = tpl["nodes"].as_array().cloned().unwrap_or_default();
    let mut nodes = Vec::with_capacity(raw_nodes.len());
    let mut edges = Vec::new();
    let mut prev_id: Option<String> = None;
    for n in raw_nodes {
        let id = n["id"].as_str().unwrap_or("step").to_string();
        let role = n["role"].as_str().unwrap_or("Agent").to_string();
        nodes.push(json!({
            "id": id,
            "role": role,
            "prompt": goal,
        }));
        if let Some(prev) = prev_id.replace(id.clone()) {
            edges.push(json!({ "from": prev, "to": id }));
        }
    }
    Ok(json!({
        "version": "flow-v1",
        "name": tpl["title"].as_str().unwrap_or("Flow"),
        "nodes": nodes,
        "edges": edges,
    }))
}

fn spawn_filtered_project_agent_stream(
    project_id: String,
    initial: Value,
    mut rx: broadcast::Receiver<Value>,
    request_id: String,
    out_tx: mpsc::Sender<String>,
) -> RpcOutcome {
    let handle = tokio::spawn(async move {
        if out_tx.send(encode_chunk(&request_id, initial)).await.is_err() {
            return;
        }
        loop {
            match rx.recv().await {
                Ok(item) => {
                    let event_project_id = item
                        .get("projectId")
                        .and_then(Value::as_str)
                        .or_else(|| item.pointer("/config/projectId").and_then(Value::as_str))
                        .or_else(|| item.pointer("/goal/projectId").and_then(Value::as_str))
                        .or_else(|| item.pointer("/task/projectId").and_then(Value::as_str))
                        .or_else(|| item.pointer("/activity/projectId").and_then(Value::as_str))
                        .or_else(|| item.pointer("/digest/projectId").and_then(Value::as_str))
                        .or_else(|| item.pointer("/head/projectId").and_then(Value::as_str))
                        .or_else(|| item.pointer("/overview/projectId").and_then(Value::as_str));
                    if event_project_id.is_some_and(|pid| pid != project_id) {
                        continue;
                    }
                    if out_tx.send(encode_chunk(&request_id, item)).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    RpcOutcome::Stream(handle)
}

pub async fn handle(
    state: Arc<AppState>,
    method: &str,
    payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
) -> RpcOutcome {
    handle_with_scope(state, method, payload, request_id, out_tx, None).await
}

pub async fn handle_with_scope(
    state: Arc<AppState>,
    method: &str,
    payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
    client_scope: Option<String>,
) -> RpcOutcome {
    let scope_ref = client_scope.as_deref();
    match method {
        // --- Streaming subscriptions ---
        "terminal.subscribeEvents" => {
            spawn_broadcast_stream(state.terminal.subscribe(), request_id, out_tx)
        }
        "todo.subscribe" => {
            let todos = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_todos_json().ok())
                .unwrap_or_default();
            spawn_snapshot_broadcast_stream(
                json!({ "type": "snapshot", "todos": todos }),
                state.events.todos.subscribe(),
                request_id,
                out_tx,
            )
        }
        "automation.subscribe" => {
            let (definitions, runs, memories) = state
                .db
                .as_ref()
                .and_then(|db| {
                    let g = db.lock().ok()?;
                    Some((
                        g.list_automations_full(None, false).ok().unwrap_or_default(),
                        g.list_automation_runs_json(None).ok().unwrap_or_default(),
                        g.list_automation_memories_json(None).ok().unwrap_or_default(),
                    ))
                })
                .unwrap_or_default();
            spawn_snapshot_broadcast_stream(
                json!({
                    "type": "snapshot",
                    "definitions": definitions,
                    "runs": runs,
                    "memories": memories,
                }),
                state.events.automations.subscribe(),
                request_id,
                out_tx,
            )
        }
        "projectAgent.subscribe" => {
            let project_id = match req_str(&payload, "projectId") {
                Ok(id) => id.to_string(),
                Err(err) => return RpcOutcome::Unary(Err(err)),
            };
            match crate::project_agent::initial_snapshot_event(&state, &project_id) {
                Ok(initial) => spawn_filtered_project_agent_stream(
                    project_id,
                    initial,
                    state.events.project_agent.subscribe(),
                    request_id,
                    out_tx,
                ),
                Err(err) => RpcOutcome::Unary(Err(err)),
            }
        }

        // --- Terminal PTY ---
        "terminal.open" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string();
            let terminal_id = payload
                .get("terminalId")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string();
            let cwd = payload
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or(".")
                .to_string();
            let cols = payload.get("cols").and_then(Value::as_u64).unwrap_or(120) as u16;
            let rows = payload.get("rows").and_then(Value::as_u64).unwrap_or(32) as u16;
            let shell = payload
                .get("shell")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let stream_output = payload
                .get("streamOutput")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let mut env_map = state.gitlab_auth.child_env_for_scope(scope_ref).await;
            if let Some(obj) = payload.get("env").and_then(Value::as_object) {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        env_map.insert(k.clone(), s.to_string());
                    }
                }
            }
            let initial_command = payload
                .get("initialCommand")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string)
                .or_else(|| {
                    payload
                        .get("providerAuthInstanceId")
                        .and_then(Value::as_str)
                        .and_then(|inst_id| resolve_provider_auth_command(&state, inst_id))
                });
            let res = state
                .terminal
                .open(TerminalOpenOptions {
                    thread_id,
                    terminal_id,
                    cwd,
                    shell,
                    cols,
                    rows,
                    env: if env_map.is_empty() { None } else { Some(env_map) },
                    initial_command,
                    stream_output,
                })
                .map(|s| serde_json::to_value(s).unwrap_or_else(|_| json!({})))
                .map_err(|e| RpcError::new(e.to_string()));
            RpcOutcome::Unary(res)
        }
        "terminal.write" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("default");
            let terminal_id = payload
                .get("terminalId")
                .and_then(Value::as_str)
                .unwrap_or("default");
            let data = payload.get("data").and_then(Value::as_str).unwrap_or("");
            let only_if_idle = payload
                .get("onlyIfIdle")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            RpcOutcome::Unary(
                state
                    .terminal
                    .write_with_options(thread_id, terminal_id, data, only_if_idle)
                    .map(|_| Value::Null)
                    .map_err(|e| match e {
                        saint_terminal::TerminalError::Busy(msg) => {
                            RpcError::with_code(msg, "TERMINAL_BUSY")
                        }
                        other => RpcError::new(other.to_string()),
                    }),
            )
        }
        "terminal.resize" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("default");
            let terminal_id = payload
                .get("terminalId")
                .and_then(Value::as_str)
                .unwrap_or("default");
            let cols = payload.get("cols").and_then(Value::as_u64).unwrap_or(120) as u16;
            let rows = payload.get("rows").and_then(Value::as_u64).unwrap_or(32) as u16;
            RpcOutcome::Unary(
                state
                    .terminal
                    .resize(thread_id, terminal_id, cols, rows)
                    .map(|_| Value::Null)
                    .map_err(|e| RpcError::new(e.to_string())),
            )
        }
        "terminal.clear" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("default");
            let terminal_id = payload
                .get("terminalId")
                .and_then(Value::as_str)
                .unwrap_or("default");
            RpcOutcome::Unary(
                state
                    .terminal
                    .clear(thread_id, terminal_id)
                    .map(|_| Value::Null)
                    .map_err(|e| RpcError::new(e.to_string())),
            )
        }
        "terminal.restart" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("default");
            let terminal_id = payload
                .get("terminalId")
                .and_then(Value::as_str)
                .unwrap_or("default");
            let cwd = payload
                .get("cwd")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let cols = payload.get("cols").and_then(Value::as_u64).map(|v| v as u16);
            let rows = payload.get("rows").and_then(Value::as_u64).map(|v| v as u16);
            let mut env_map = state.gitlab_auth.child_env_for_scope(scope_ref).await;
            if let Some(obj) = payload.get("env").and_then(Value::as_object) {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        env_map.insert(k.clone(), s.to_string());
                    }
                }
            }
            RpcOutcome::Unary(
                state
                    .terminal
                    .restart_with_env(
                        thread_id,
                        terminal_id,
                        cwd,
                        cols,
                        rows,
                        if env_map.is_empty() { None } else { Some(env_map) },
                    )
                    .map(|s| serde_json::to_value(s).unwrap_or_else(|_| json!({})))
                    .map_err(|e| RpcError::new(e.to_string())),
            )
        }
        "terminal.close" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("default");
            let terminal_id = payload.get("terminalId").and_then(Value::as_str);
            let only_if_idle = payload
                .get("onlyIfIdle")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            RpcOutcome::Unary(
                state
                    .terminal
                    .close_with_options(thread_id, terminal_id, only_if_idle)
                    .map(|_| Value::Null)
                    .map_err(|e| match e {
                        saint_terminal::TerminalError::Busy(msg) => {
                            RpcError::with_code(msg, "TERMINAL_BUSY")
                        }
                        other => RpcError::new(other.to_string()),
                    }),
            )
        }
        "terminal.ackOutput" => {
            let res = (|| {
                let thread_id = req_str(&payload, "threadId")?;
                let terminal_id = payload
                    .get("terminalId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default");
                let bytes = payload
                    .get("bytes")
                    .and_then(Value::as_u64)
                    .filter(|b| *b >= 1)
                    .ok_or_else(|| {
                        RpcError::with_code("bytes must be a positive integer", "INVALID_INPUT")
                    })? as usize;
                state
                    .terminal
                    .ack_output(thread_id, terminal_id, bytes)
                    .map_err(|e| RpcError::new(e.to_string()))?;
                Ok(Value::Null)
            })();
            RpcOutcome::Unary(res)
        }

        // --- Todos ---
        "todo.create" => {
            let res = (|| {
                let title = req_str(&payload, "title")?;
                let id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("todo-{}", Uuid::new_v4()));
                let notes = payload.get("notes").and_then(Value::as_str).unwrap_or("");
                let priority = payload
                    .get("priority")
                    .and_then(Value::as_str)
                    .unwrap_or("none");
                let project_id = payload.get("projectId").and_then(Value::as_str);
                let due_date = payload.get("dueDate").and_then(Value::as_str);
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let todo = db
                    .lock()
                    .unwrap()
                    .create_todo(&id, title, notes, priority, project_id, due_date)
                    .map_err(|e| RpcError::new(e.to_string()))?;
                let _ = state
                    .events
                    .todos
                    .send(json!({ "type": "todo-upserted", "todo": todo }));
                Ok(todo)
            })();
            RpcOutcome::Unary(res)
        }
        "todo.list" => {
            let todos = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_todos_json().ok())
                .unwrap_or_default();
            RpcOutcome::Unary(Ok(json!({ "todos": todos })))
        }
        "todo.update" => {
            let res = (|| {
                let id = req_str(&payload, "id")?;
                let title = payload.get("title").and_then(Value::as_str);
                let notes = payload.get("notes").and_then(Value::as_str);
                let priority = payload.get("priority").and_then(Value::as_str);
                let completed = payload.get("completed").and_then(Value::as_bool);
                let project_id = payload
                    .get("projectId")
                    .map(|v| v.as_str().filter(|s| !s.trim().is_empty()));
                let due_date = payload
                    .get("dueDate")
                    .map(|v| v.as_str().filter(|s| !s.trim().is_empty()));
                let thread_id = payload
                    .get("threadId")
                    .map(|v| v.as_str().filter(|s| !s.trim().is_empty()));
                let delegation_base_turn_id = payload
                    .get("delegationBaseTurnId")
                    .map(|v| v.as_str().filter(|s| !s.trim().is_empty()));
                let expected_thread_id = payload
                    .get("expectedThreadId")
                    .map(|v| v.as_str().filter(|s| !s.trim().is_empty()));
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let updated = db
                    .lock()
                    .unwrap()
                    .update_todo_full(
                        id,
                        title,
                        notes,
                        priority,
                        completed,
                        project_id,
                        due_date,
                        thread_id,
                        delegation_base_turn_id,
                        expected_thread_id,
                    )
                    .map_err(|e| RpcError::new(e.to_string()))?
                    .ok_or_else(|| {
                        if expected_thread_id.is_some() {
                            RpcError::with_code(
                                "Todo thread assignment changed concurrently.",
                                "CONFLICT",
                            )
                        } else {
                            RpcError::with_code(format!("Todo not found: {id}"), "NOT_FOUND")
                        }
                    })?;
                let _ = state
                    .events
                    .todos
                    .send(json!({ "type": "todo-upserted", "todo": updated }));
                Ok(updated)
            })();
            RpcOutcome::Unary(res)
        }
        "todo.delete" => {
            let res = (|| {
                let id = req_str(&payload, "id")?;
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let _ = db
                    .lock()
                    .unwrap()
                    .delete_todo(id)
                    .map_err(|e| RpcError::new(e.to_string()))?;
                let _ = state
                    .events
                    .todos
                    .send(json!({ "type": "todo-deleted", "todoId": id }));
                Ok(Value::Null)
            })();
            RpcOutcome::Unary(res)
        }

        // --- Automations ---
        "automation.create" => {
            let res = (|| {
                let project_id = req_str(&payload, "projectId")?;
                let name = req_str(&payload, "name")?;
                let prompt = req_str(&payload, "prompt")?;
                let mode = payload
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("standalone");
                let model_selection = payload
                    .get("modelSelection")
                    .ok_or_else(|| RpcError::new("Automation: Select a model and reasoning effort."))?;
                if mode != "heartbeat" {
                    validate_effort_value(model_selection, "Automation")?;
                }
                let target_thread_id = payload
                    .get("targetThreadId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                if mode == "heartbeat" && target_thread_id.is_none() {
                    return Err(RpcError::with_code(
                        "Heartbeat automations require a target thread.",
                        "INVALID_INPUT",
                    ));
                }
                let id = format!("automation:{}", Uuid::new_v4());
                let schedule = payload
                    .get("schedule")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "manual" }));
                let proposal_state = payload
                    .get("proposalState")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let enabled = if proposal_state.as_deref() == Some("pending") {
                    false
                } else {
                    payload.get("enabled").and_then(Value::as_bool).unwrap_or(true)
                };
                let retry_policy = payload
                    .get("retryPolicy")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "none" }));
                let completion_policy = payload
                    .get("completionPolicy")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "none" }));
                let acknowledged_risks = payload
                    .get("acknowledgedRisks")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                let stop_after = match payload.get("stopAfterConsecutiveFailures") {
                    Some(Value::Null) => None,
                    Some(v) => v.as_i64(),
                    None => Some(3),
                };
                let max_runtime = match payload.get("maxRuntimeSeconds") {
                    Some(Value::Null) => None,
                    Some(v) => v.as_i64(),
                    None => Some(3600),
                };

                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let created = db
                    .lock()
                    .unwrap()
                    .create_automation_full(&AutomationCreateParams {
                        automation_id: id,
                        project_id: project_id.to_string(),
                        source_thread_id: payload
                            .get("sourceThreadId")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        name: name.to_string(),
                        prompt: prompt.to_string(),
                        schedule_json: schedule.to_string(),
                        enabled,
                        next_run_at: None,
                        model_selection_json: model_selection.to_string(),
                        provider_options_json: payload
                            .get("providerOptions")
                            .filter(|v| v.is_object())
                            .map(Value::to_string),
                        runtime_mode: payload
                            .get("runtimeMode")
                            .and_then(Value::as_str)
                            .unwrap_or("approval-required")
                            .to_string(),
                        interaction_mode: payload
                            .get("interactionMode")
                            .and_then(Value::as_str)
                            .unwrap_or("default")
                            .to_string(),
                        worktree_mode: payload
                            .get("worktreeMode")
                            .and_then(Value::as_str)
                            .unwrap_or("auto")
                            .to_string(),
                        mode: mode.to_string(),
                        target_thread_id,
                        proposal_state,
                        notification_policy: payload
                            .get("notificationPolicy")
                            .and_then(Value::as_str)
                            .unwrap_or("all")
                            .to_string(),
                        heartbeat_cooldown_seconds: payload
                            .get("heartbeatCooldownSeconds")
                            .and_then(Value::as_i64)
                            .unwrap_or(60),
                        max_iterations: payload.get("maxIterations").and_then(Value::as_i64),
                        stop_after_consecutive_failures: stop_after,
                        completion_policy_json: completion_policy.to_string(),
                        minimum_interval_seconds: payload
                            .get("minimumIntervalSeconds")
                            .and_then(Value::as_i64)
                            .unwrap_or(60),
                        max_runtime_seconds: max_runtime,
                        retry_policy_json: retry_policy.to_string(),
                        misfire_policy: payload
                            .get("misfirePolicy")
                            .and_then(Value::as_str)
                            .unwrap_or("coalesce")
                            .to_string(),
                        acknowledged_risks_json: acknowledged_risks.to_string(),
                        managed_by_project: false,
                    })
                    .map_err(|e| RpcError::new(e.to_string()))?;
                let _ = state.events.automations.send(json!({
                    "type": "definition-upserted",
                    "definition": created,
                }));
                Ok(created)
            })();
            RpcOutcome::Unary(res)
        }
        "automation.list" => {
            let project_id = payload.get("projectId").and_then(Value::as_str);
            let include_archived = payload
                .get("includeArchived")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (definitions, runs, memories) = state
                .db
                .as_ref()
                .and_then(|db| {
                    let g = db.lock().ok()?;
                    Some((
                        g.list_automations_full(project_id, include_archived)
                            .ok()
                            .unwrap_or_default(),
                        g.list_automation_runs_json(project_id)
                            .ok()
                            .unwrap_or_default(),
                        g.list_automation_memories_json(project_id)
                            .ok()
                            .unwrap_or_default(),
                    ))
                })
                .unwrap_or_default();
            RpcOutcome::Unary(Ok(json!({
                "definitions": definitions,
                "runs": runs,
                "memories": memories,
            })))
        }
        "automation.update" => {
            let res = (|| {
                let id = req_str(&payload, "id")?;
                let model_selection_json = if let Some(ms) = payload.get("modelSelection") {
                    validate_effort_value(ms, "Automation")?;
                    Some(ms.to_string())
                } else {
                    None
                };
                let upd = AutomationUpdateParams {
                    project_id: payload
                        .get("projectId")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    source_thread_id: payload
                        .get("sourceThreadId")
                        .map(|v| v.as_str().map(ToString::to_string)),
                    name: payload
                        .get("name")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    prompt: payload
                        .get("prompt")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    schedule_json: payload.get("schedule").map(Value::to_string),
                    enabled: payload.get("enabled").and_then(Value::as_bool),
                    next_run_at: payload
                        .get("nextRunAt")
                        .map(|v| v.as_str().map(ToString::to_string)),
                    model_selection_json,
                    provider_options_json: payload.get("providerOptions").map(|v| {
                        if v.is_object() {
                            Some(v.to_string())
                        } else {
                            None
                        }
                    }),
                    runtime_mode: payload
                        .get("runtimeMode")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    interaction_mode: payload
                        .get("interactionMode")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    worktree_mode: payload
                        .get("worktreeMode")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    mode: payload
                        .get("mode")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    target_thread_id: payload
                        .get("targetThreadId")
                        .map(|v| v.as_str().map(ToString::to_string)),
                    proposal_state: payload
                        .get("proposalState")
                        .map(|v| v.as_str().map(ToString::to_string)),
                    notification_policy: payload
                        .get("notificationPolicy")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    heartbeat_cooldown_seconds: payload
                        .get("heartbeatCooldownSeconds")
                        .and_then(Value::as_i64),
                    max_iterations: payload.get("maxIterations").map(Value::as_i64),
                    stop_after_consecutive_failures: payload
                        .get("stopAfterConsecutiveFailures")
                        .map(Value::as_i64),
                    completion_policy_json: payload.get("completionPolicy").map(Value::to_string),
                    minimum_interval_seconds: payload
                        .get("minimumIntervalSeconds")
                        .and_then(Value::as_i64),
                    max_runtime_seconds: payload.get("maxRuntimeSeconds").map(Value::as_i64),
                    retry_policy_json: payload.get("retryPolicy").map(Value::to_string),
                    misfire_policy: payload
                        .get("misfirePolicy")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    acknowledged_risks_json: payload.get("acknowledgedRisks").map(Value::to_string),
                };
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let updated = db
                    .lock()
                    .unwrap()
                    .update_automation_full(id, &upd)
                    .map_err(|e| RpcError::new(e.to_string()))?
                    .ok_or_else(|| {
                        RpcError::with_code("Automation was not found.", "NOT_FOUND")
                    })?;
                let _ = state.events.automations.send(json!({
                    "type": "definition-upserted",
                    "definition": updated,
                }));
                Ok(updated)
            })();
            RpcOutcome::Unary(res)
        }
        "automation.delete" => {
            let res = (|| {
                let id = req_str(&payload, "id")?;
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let _ = db
                    .lock()
                    .unwrap()
                    .delete_automation(id)
                    .map_err(|e| RpcError::new(e.to_string()))?;
                let _ = state.events.automations.send(json!({
                    "type": "definition-deleted",
                    "automationId": id,
                }));
                Ok(Value::Null)
            })();
            RpcOutcome::Unary(res)
        }
        "automation.getMemory" => {
            let id = payload
                .get("automationId")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let memory = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.get_automation_memory_json(id).ok().flatten())
                .unwrap_or(Value::Null);
            RpcOutcome::Unary(Ok(memory))
        }
        "automation.runNow" => {
            let res = (|| {
                let automation_id = req_str(&payload, "automationId")?;
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let guard = db.lock().unwrap();
                let def = guard
                    .get_automation_json(automation_id)
                    .map_err(|e| RpcError::new(e.to_string()))?
                    .ok_or_else(|| {
                        RpcError::with_code("Automation was not found.", "NOT_FOUND")
                    })?;
                if !def["archivedAt"].is_null() {
                    return Err(RpcError::with_code(
                        "Automation has been deleted.",
                        "INVALID_INPUT",
                    ));
                }
                if def["proposalState"].as_str() == Some("pending") {
                    return Err(RpcError::with_code(
                        "Pending automation proposals must be accepted before they can run.",
                        "INVALID_INPUT",
                    ));
                }
                let mode = def["mode"].as_str().unwrap_or("standalone");
                let target_thread = def["targetThreadId"].as_str().map(ToString::to_string);
                if mode == "heartbeat" && target_thread.is_none() {
                    return Err(RpcError::with_code(
                        "Heartbeat automation has no target thread to continue.",
                        "INVALID_INPUT",
                    ));
                }
                let project_id = def["projectId"].as_str().unwrap_or_default();
                let run_id = format!("automation-run:{}", Uuid::new_v4());
                let needs_thread_create = target_thread.is_none();
                let thread_id = target_thread.unwrap_or_else(|| format!("auto-thread-{}", Uuid::new_v4()));
                let msg_id = format!("auto-msg-{}", Uuid::new_v4());
                let create_cmd_id = format!("auto-create-{run_id}");
                let turn_cmd_id = format!("auto-turn-{run_id}");
                let iteration_num = def["iterationCount"].as_i64().unwrap_or(0) + 1;
                let provider = def
                    .pointer("/modelSelection/provider")
                    .and_then(Value::as_str)
                    .unwrap_or("codex");
                let runtime_mode = def["runtimeMode"].as_str().unwrap_or("approval-required");
                let mut caps = vec!["send-turn"];
                if def["worktreeMode"].as_str() != Some("local") {
                    caps.push("create-worktree");
                }
                if runtime_mode == "full-access" {
                    caps.push("full-access");
                }
                let perm = json!({
                    "provider": provider,
                    "modelSelection": def["modelSelection"],
                    "iterationNumber": iteration_num,
                    "runtimeMode": runtime_mode,
                    "interactionMode": def["interactionMode"],
                    "worktreeMode": def["worktreeMode"],
                    "allowedCapabilities": caps,
                    "createdAt": now_iso(),
                });
                let run = guard
                    .create_automation_run(
                        &run_id,
                        automation_id,
                        project_id,
                        Some(&thread_id),
                        "manual",
                        "running",
                        Some(&create_cmd_id),
                        Some(&turn_cmd_id),
                        Some(&msg_id),
                        &perm.to_string(),
                    )
                    .map_err(|e| RpcError::new(e.to_string()))?;
                if let Ok(Some(updated_def)) = guard.get_automation_json(automation_id) {
                    let _ = state.events.automations.send(json!({
                        "type": "definition-upserted",
                        "definition": updated_def,
                    }));
                }
                let _ = state.events.automations.send(json!({
                    "type": "run-upserted",
                    "run": run,
                }));

                // Dispatch the real thread creation + turn start asynchronously.
                let state_exec = state.clone();
                let auto_name = def["name"].as_str().unwrap_or("Automation").to_string();
                let auto_prompt = def["prompt"].as_str().unwrap_or("").to_string();
                let auto_model = def["modelSelection"].clone();
                let auto_runtime_mode = runtime_mode.to_string();
                let auto_interaction_mode = def["interactionMode"]
                    .as_str()
                    .unwrap_or("default")
                    .to_string();
                let auto_project_id = project_id.to_string();
                let auto_thread_id = thread_id.clone();
                let create_cmd_owned = create_cmd_id.clone();
                let turn_cmd_owned = turn_cmd_id.clone();
                let msg_id_owned = msg_id.clone();
                tokio::spawn(async move {
                    if needs_thread_create {
                        let create_cmd = json!({
                            "type": "thread.create",
                            "commandId": create_cmd_owned,
                            "threadId": auto_thread_id,
                            "projectId": auto_project_id,
                            "title": auto_name,
                            "modelSelection": auto_model,
                            "runtimeMode": auto_runtime_mode,
                            "interactionMode": auto_interaction_mode,
                            "createdAt": now_iso(),
                        });
                        let _ = crate::rpc::orchestration::dispatch_command(
                            state_exec.clone(),
                            create_cmd,
                        )
                        .await;
                    }
                    if !auto_prompt.trim().is_empty() {
                        let turn_cmd = json!({
                            "type": "thread.turn.start",
                            "commandId": turn_cmd_owned,
                            "threadId": auto_thread_id,
                            "message": {
                                "messageId": msg_id_owned,
                                "role": "user",
                                "text": auto_prompt,
                                "attachments": [],
                            },
                            "modelSelection": auto_model,
                            "runtimeMode": auto_runtime_mode,
                            "interactionMode": auto_interaction_mode,
                            "createdAt": now_iso(),
                        });
                        let _ = crate::rpc::orchestration::dispatch_command(
                            state_exec,
                            turn_cmd,
                        )
                        .await;
                    }
                });

                Ok(json!({ "run": run }))
            })();
            RpcOutcome::Unary(res)
        }
        "automation.cancelRun" => {
            let res = (|| {
                let run_id = req_str(&payload, "runId")?;
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let run = db
                    .lock()
                    .unwrap()
                    .cancel_automation_run(run_id)
                    .map_err(|e| RpcError::new(e.to_string()))?
                    .ok_or_else(|| {
                        RpcError::with_code("Automation run was not found.", "NOT_FOUND")
                    })?;
                let _ = state.events.automations.send(json!({
                    "type": "run-upserted",
                    "run": run,
                }));
                Ok(json!({ "run": run }))
            })();
            RpcOutcome::Unary(res)
        }
        "automation.markRunRead" => {
            let res = (|| {
                let run_id = req_str(&payload, "runId")?;
                let unread = payload
                    .get("unread")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| RpcError::with_code("unread boolean is required", "INVALID_INPUT"))?;
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let run = db
                    .lock()
                    .unwrap()
                    .mark_automation_run_read(run_id, unread)
                    .map_err(|e| RpcError::new(e.to_string()))?
                    .ok_or_else(|| {
                        RpcError::with_code("Automation run was not found.", "NOT_FOUND")
                    })?;
                let _ = state.events.automations.send(json!({
                    "type": "run-upserted",
                    "run": run,
                }));
                Ok(json!({ "run": run }))
            })();
            RpcOutcome::Unary(res)
        }
        "automation.archiveRun" => {
            let res = (|| {
                let run_id = req_str(&payload, "runId")?;
                let archived = payload
                    .get("archived")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        RpcError::with_code("archived boolean is required", "INVALID_INPUT")
                    })?;
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let run = db
                    .lock()
                    .unwrap()
                    .archive_automation_run(run_id, archived)
                    .map_err(|e| RpcError::new(e.to_string()))?
                    .ok_or_else(|| {
                        RpcError::with_code("Automation run was not found.", "NOT_FOUND")
                    })?;
                let _ = state.events.automations.send(json!({
                    "type": "run-upserted",
                    "run": run,
                }));
                Ok(json!({ "run": run }))
            })();
            RpcOutcome::Unary(res)
        }
        "automation.resolveProposal" => {
            let res = (|| {
                let automation_id = req_str(&payload, "automationId")?;
                let resolution = req_str(&payload, "resolution")?;
                if resolution != "accepted" && resolution != "dismissed" {
                    return Err(RpcError::with_code(
                        "resolution must be 'accepted' or 'dismissed'",
                        "INVALID_INPUT",
                    ));
                }
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let def = db
                    .lock()
                    .unwrap()
                    .resolve_automation_proposal(automation_id, resolution, None)
                    .map_err(|e| RpcError::new(e.to_string()))?
                    .ok_or_else(|| {
                        RpcError::with_code(
                            "Automation proposal is no longer pending.",
                            "CONFLICT",
                        )
                    })?;
                if resolution == "accepted" {
                    let _ = state.events.automations.send(json!({
                        "type": "definition-upserted",
                        "definition": def,
                    }));
                } else {
                    let _ = state.events.automations.send(json!({
                        "type": "definition-deleted",
                        "automationId": automation_id,
                    }));
                }
                Ok(json!({ "definition": def }))
            })();
            RpcOutcome::Unary(res)
        }

        // --- Flows & Ledger & SAP ---
        "flow.templates" => RpcOutcome::Unary(Ok(json!({ "templates": flow_templates() }))),
        "flow.list" => {
            let project_id = payload.get("projectId").and_then(Value::as_str);
            let mut runs = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_flow_runs_json().ok())
                .unwrap_or_default();
            if let Some(pid) = project_id {
                runs.retain(|r| r["projectId"].as_str() == Some(pid));
            }
            RpcOutcome::Unary(Ok(json!({ "runs": runs })))
        }
        "flow.get" => {
            let flow_id = payload.get("flowId").and_then(Value::as_str).unwrap_or("");
            let view = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.get_flow_run_view(flow_id).ok().flatten())
                .unwrap_or(Value::Null);
            RpcOutcome::Unary(Ok(json!({ "view": view })))
        }
        "flow.start" => {
            let res = (|| {
                let project_id = req_str(&payload, "projectId")?;
                let ms = payload
                    .get("modelSelection")
                    .or_else(|| payload.get("defaultModelSelection"))
                    .ok_or_else(|| RpcError::new("Flow: Select a model and reasoning effort."))?;
                validate_effort_value(ms, "Flow")?;
                let runtime_mode = payload
                    .get("runtimeMode")
                    .and_then(Value::as_str)
                    .unwrap_or("approval-required");
                let spec = build_flow_spec_for_start(&payload)?;
                let flow_id = format!("flow-{}", Uuid::new_v4());
                let now = now_iso();
                let run_record = json!({
                    "id": flow_id,
                    "projectId": project_id,
                    "spec": spec,
                    "status": "running",
                    "statusReason": Value::Null,
                    "modelSelection": ms,
                    "runtimeMode": runtime_mode,
                    "consecutiveFailures": 0,
                    "startedBy": "user",
                    "nestingDepth": 0,
                    "revision": 1,
                    "createdAt": now,
                    "updatedAt": now,
                });
                let mut node_records = Vec::new();
                if let Some(spec_nodes) = spec["nodes"].as_array() {
                    for (idx, spec_node) in spec_nodes.iter().enumerate() {
                        let nid = spec_node["id"].as_str().unwrap_or("step");
                        let status = if idx == 0 { "ready" } else { "pending" };
                        node_records.push(json!({
                            "flowId": flow_id,
                            "nodeId": nid,
                            "status": status,
                            "threadId": Value::Null,
                            "attempts": 0,
                            "depth": idx,
                            "statusReason": Value::Null,
                            "handoff": Value::Null,
                            "revision": 1,
                            "updatedAt": now,
                        }));
                    }
                }
                if let Some(db) = &state.db {
                    let guard = db.lock().unwrap();
                    guard
                        .upsert_flow_run(
                            &flow_id,
                            project_id,
                            "running",
                            1,
                            &run_record.to_string(),
                        )
                        .map_err(|e| RpcError::new(e.to_string()))?;
                    for node in &node_records {
                        let nid = node["nodeId"].as_str().unwrap_or("step");
                        let st = node["status"].as_str().unwrap_or("pending");
                        let _ = guard.upsert_flow_node(&flow_id, nid, st, None, 1, &node.to_string());
                    }
                    let _ = guard.append_ledger_event(
                        "flow.started",
                        "user",
                        Some(&flow_id),
                        None,
                        &run_record.to_string(),
                    );
                }
                let spec_clone = spec.clone();
                let flow_id_exec = flow_id.clone();
                let project_id_exec = project_id.to_string();
                let ms_exec = ms.clone();
                let runtime_mode_exec = runtime_mode.to_string();
                let state_exec = state.clone();
                tokio::spawn(async move {
                    run_flow_dag_async(
                        state_exec,
                        flow_id_exec,
                        project_id_exec,
                        spec_clone,
                        ms_exec,
                        runtime_mode_exec,
                    )
                    .await;
                });

                Ok(json!({
                    "run": run_record,
                    "nodes": node_records,
                    "approvedEdges": [],
                }))
            })();
            RpcOutcome::Unary(res)
        }
        "flow.saveSpec" => {
            let res = (|| {
                let project_id = req_str(&payload, "projectId")?;
                let yaml = req_str(&payload, "yaml")?;
                let parsed: Value = serde_yaml::from_str(yaml)
                    .map_err(|e| RpcError::new(format!("FlowServiceError: Invalid YAML: {e}")))?;
                if parsed.get("version").and_then(Value::as_str) != Some("flow-v1") {
                    return Err(RpcError::new(
                        "SchemaError: Expected \"flow-v1\" at [\"version\"]",
                    ));
                }
                let name = parsed
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| RpcError::new("SchemaError: Missing key at [\"name\"]"))?;
                if !parsed.get("nodes").is_some_and(Value::is_array) {
                    return Err(RpcError::new("SchemaError: Missing key at [\"nodes\"]"));
                }
                if !parsed.get("edges").is_some_and(Value::is_array) {
                    return Err(RpcError::new("SchemaError: Missing key at [\"edges\"]"));
                }
                let project = state
                    .db
                    .as_ref()
                    .and_then(|db| db.lock().ok()?.get_project_json(project_id).ok().flatten())
                    .ok_or_else(|| RpcError::new(format!("Project not found: {project_id}")))?;
                let root = project["workspaceRoot"].as_str().unwrap_or(".");
                let slug: String = name
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() {
                            c.to_ascii_lowercase()
                        } else {
                            '-'
                        }
                    })
                    .collect();
                let clean_slug = slug.trim_matches('-');
                if clean_slug.is_empty() {
                    return Err(RpcError::with_code(
                        "Flow name must contain alphanumeric characters.",
                        "INVALID_INPUT",
                    ));
                }
                let rel = format!("flows/{clean_slug}.yaml");
                let full = crate::http_native::resolve_contained_path(Path::new(root), &rel)
                    .map_err(RpcError::new)?;
                if let Some(parent) = full.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                std::fs::write(&full, yaml).map_err(|e| RpcError::new(e.to_string()))?;
                Ok(json!({ "path": rel }))
            })();
            RpcOutcome::Unary(res)
        }
        "flow.specs" => {
            let res = (|| {
                let project_id = req_str(&payload, "projectId")?;
                let project = state
                    .db
                    .as_ref()
                    .and_then(|db| db.lock().ok()?.get_project_json(project_id).ok().flatten())
                    .ok_or_else(|| RpcError::new(format!("Project not found: {project_id}")))?;
                let root = Path::new(project["workspaceRoot"].as_str().unwrap_or("."));
                let flows_dir = root.join("flows");
                let mut specs = Vec::new();
                if let Ok(rd) = std::fs::read_dir(&flows_dir) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        if matches!(p.extension().and_then(|s| s.to_str()), Some("yaml" | "yml")) {
                            if let Ok(yaml) = std::fs::read_to_string(&p) {
                                let rel = format!("flows/{}", entry.file_name().to_string_lossy());
                                specs.push(json!({ "path": rel, "yaml": yaml }));
                            }
                        }
                    }
                }
                Ok(json!({ "specs": specs }))
            })();
            RpcOutcome::Unary(res)
        }
        "flow.action" => {
            let res = (|| {
                let flow_id = req_str(&payload, "flowId")?;
                let action = req_str(&payload, "action")?;
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let guard = db.lock().unwrap();
                let now = now_iso();
                match action {
                    "pause" => {
                        let _ = guard.update_flow_run_status(flow_id, "paused", &now);
                    }
                    "resume" => {
                        let _ = guard.update_flow_run_status(flow_id, "running", &now);
                    }
                    "cancel" => {
                        let _ = guard.update_flow_run_status(flow_id, "cancelled", &now);
                    }
                    "approveEdge" => {
                        let from = req_str(&payload, "from")?;
                        let to = req_str(&payload, "to")?;
                        let edge_key = format!("{from}->{to}");
                        let _ = guard.upsert_flow_edge_approval(flow_id, &edge_key, "user");
                    }
                    "approveNode" => {
                        let node_id = req_str(&payload, "nodeId")?;
                        let _ = guard.update_flow_node_status(flow_id, node_id, "settled", None);
                    }
                    "retryNode" | "continueNode" => {
                        let node_id = req_str(&payload, "nodeId")?;
                        let _ = guard.update_flow_node_status(flow_id, node_id, "ready", None);
                    }
                    "rerunGate" => {
                        let node_id = req_str(&payload, "nodeId")?;
                        let _ = guard.update_flow_node_status(flow_id, node_id, "gating", None);
                    }
                    other => {
                        return Err(RpcError::with_code(
                            format!("Unknown flow action: {other}"),
                            "INVALID_INPUT",
                        ));
                    }
                }
                let view = guard
                    .get_flow_run_view(flow_id)
                    .map_err(|e| RpcError::new(e.to_string()))?
                    .unwrap_or(Value::Null);
                Ok(json!({ "view": view }))
            })();
            RpcOutcome::Unary(res)
        }
        "flow.killAll" => {
            let mut cancelled = 0usize;
            if let Some(db) = &state.db {
                let now = now_iso();
                if let Ok(n) = db.lock().unwrap().kill_all_flow_runs(&now) {
                    cancelled = n;
                }
            }
            RpcOutcome::Unary(Ok(json!({ "cancelled": cancelled })))
        }

        "ledger.verify" => {
            let (intact, count, broken_at_seq) = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.verify_ledger().ok())
                .unwrap_or((true, 0, None));
            RpcOutcome::Unary(Ok(json!({
                "intact": intact,
                "count": count,
                "brokenAtSeq": broken_at_seq,
            })))
        }
        "ledger.list" => {
            let flow_id = payload.get("flowId").and_then(Value::as_str).unwrap_or("");
            let after_seq = payload.get("afterSeq").and_then(Value::as_i64).unwrap_or(0);
            let events = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_ledger_events(flow_id, after_seq).ok())
                .unwrap_or_default();
            RpcOutcome::Unary(Ok(json!({ "events": events })))
        }
        "ledger.export" => {
            let res = (|| {
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let jsonl = db
                    .lock()
                    .unwrap()
                    .export_ledger_jsonl()
                    .map_err(|e| RpcError::new(e.to_string()))?;
                Ok(json!({ "jsonl": jsonl }))
            })();
            RpcOutcome::Unary(res)
        }
        "ledger.handle" => {
            let res = (|| {
                let handle = req_str(&payload, "handle")?;
                let from_line = payload
                    .get("fromLine")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                let to_line = payload
                    .get("toLine")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let found = db
                    .lock()
                    .unwrap()
                    .get_ledger_handle(handle, from_line, to_line)
                    .map_err(|e| RpcError::new(e.to_string()))?
                    .unwrap_or(Value::Null);
                Ok(json!({ "handle": found }))
            })();
            RpcOutcome::Unary(res)
        }

        "sap.list" => {
            let flow_id = payload.get("flowId").and_then(Value::as_str).unwrap_or("");
            let messages = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_sap_messages(flow_id).ok())
                .unwrap_or_default();
            let mut asks = 0u64;
            let mut answered_by_saint = 0u64;
            let mut unverified_claims = 0u64;
            let mut dropped = 0u64;
            for msg in &messages {
                if msg["act"].as_str() == Some("ASK") {
                    asks += 1;
                }
                if msg["answeredBy"].as_str() == Some("saint") {
                    answered_by_saint += 1;
                }
                if msg["act"].as_str() == Some("CLAIM") && msg["verified"].as_bool() == Some(false) {
                    unverified_claims += 1;
                }
                if msg["state"].as_str() == Some("dropped") {
                    dropped += 1;
                }
            }
            RpcOutcome::Unary(Ok(json!({
                "messages": messages,
                "stats": {
                    "asks": asks,
                    "answeredBySaint": answered_by_saint,
                    "unverifiedClaims": unverified_claims,
                    "dropped": dropped,
                },
            })))
        }

        // --- Cyber Security ---
        "cyberSecurity.status" => {
            let project_id = payload.get("projectId").and_then(Value::as_str).unwrap_or("");
            let (assessment, findings) = state
                .db
                .as_ref()
                .and_then(|db| {
                    let g = db.lock().ok()?;
                    Some((
                        g.latest_cyber_assessment(project_id).ok().flatten(),
                        g.list_cyber_findings(project_id).ok().unwrap_or_default(),
                    ))
                })
                .unwrap_or((None, vec![]));
            RpcOutcome::Unary(Ok(json!({
                "assessment": assessment,
                "findings": findings,
                "scanners": [],
            })))
        }
        "cyberSecurity.start" => {
            let res: Result<Value, RpcError> = async {
                let project_id = req_str(&payload, "projectId")?.to_string();
                let ms = payload.get("modelSelection").ok_or_else(|| {
                    RpcError::new("Cyber Security: Select a model and reasoning effort.")
                })?;
                validate_effort_value(ms, "Cyber Security")?;
                let assessment_id = format!("csa-{}", Uuid::new_v4());
                let threshold = payload
                    .get("threshold")
                    .and_then(Value::as_str)
                    .unwrap_or("high")
                    .to_string();

                let root = state.db.as_ref().and_then(|db_mutex| {
                    db_mutex
                        .lock()
                        .ok()?
                        .get_project_json(&project_id)
                        .ok()
                        .flatten()
                        .and_then(|p| p["workspaceRoot"].as_str().map(ToString::to_string))
                });

                type FindingTuple = (
                    String,
                    &'static str,
                    &'static str,
                    String,
                    Option<i64>,
                    &'static str,
                    &'static str,
                );
                let scanned: Vec<FindingTuple> = if let Some(root_dir) = root {
                    tokio::task::spawn_blocking(move || {
                        let mut out = Vec::new();
                        for entry in walkdir::WalkDir::new(&root_dir)
                            .max_depth(4)
                            .into_iter()
                            .filter_entry(|e| {
                                e.depth() == 0
                                    || !e.file_type().is_dir()
                                    || !matches!(
                                        e.file_name().to_string_lossy().as_ref(),
                                        ".git" | "node_modules" | "target" | "dist"
                                    )
                            })
                            .flatten()
                            .take(400)
                        {
                            if !entry.file_type().is_file() {
                                continue;
                            }
                            let fname = entry.file_name().to_string_lossy();
                            let rel = entry
                                .path()
                                .strip_prefix(&root_dir)
                                .unwrap_or(entry.path())
                                .to_string_lossy()
                                .replace('\\', "/");
                            if fname == ".env" || fname == ".env.local" {
                                out.push((
                                    "Environment secret file present in workspace".to_string(),
                                    "medium",
                                    "secrets",
                                    rel.clone(),
                                    None,
                                    "Ensure .env files are gitignored and contain no production credentials.",
                                    "Add .env* to .gitignore and rotate any exposed secrets.",
                                ));
                            }
                            if entry.metadata().map(|m| m.len()).unwrap_or(0) <= 262_144 {
                                if let Ok(bytes) = std::fs::read(entry.path()) {
                                    for (idx, line) in bytes.split(|&b| b == b'\n').enumerate() {
                                        if line.windows(4).any(|w| w == b"AKIA" || w == b"ghp_")
                                            || line.windows(16).any(|w| w == b"PRIVATE KEY-----")
                                        {
                                            out.push((
                                                "Potential hardcoded credential detected".to_string(),
                                                "high",
                                                "secrets",
                                                rel.clone(),
                                                Some((idx + 1) as i64),
                                                "Matched high-entropy secret marker pattern.",
                                                "Move secret to environment variables or a secret manager and revoke it.",
                                            ));
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        out
                    })
                    .await
                    .unwrap_or_default()
                } else {
                    Vec::new()
                };

                let verdict = if scanned.is_empty() { "pass" } else { "fail" };
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let assessment = {
                    let guard = db.lock().unwrap();
                    for (title, sev, cat, rel, line, desc, rem) in &scanned {
                        let _ = guard.insert_cyber_finding(
                            &format!("csf-{}", Uuid::new_v4()),
                            &project_id,
                            &assessment_id,
                            title,
                            sev,
                            cat,
                            Some(rel.as_str()),
                            *line,
                            desc,
                            rem,
                        );
                    }
                    guard
                        .insert_cyber_assessment(
                            &assessment_id,
                            &project_id,
                            verdict,
                            &threshold,
                            "{}",
                            "[\"secrets\",\"env\"]",
                        )
                        .map_err(|e| RpcError::new(e.to_string()))?;
                    guard
                        .latest_cyber_assessment(&project_id)
                        .map_err(|e| RpcError::new(e.to_string()))?
                        .ok_or_else(|| RpcError::new("Failed to read created assessment"))?
                };
                Ok(assessment)
            }
            .await;
            RpcOutcome::Unary(res)
        }
        "cyberSecurity.setFindingStatus" => {
            let res = (|| {
                let project_id = req_str(&payload, "projectId")?;
                let finding_id = req_str(&payload, "findingId")?;
                let status = req_str(&payload, "status")?;
                let fix_thread_id = payload.get("fixThreadId").and_then(Value::as_str);
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                db.lock()
                    .unwrap()
                    .update_cyber_security_finding_status(
                        project_id,
                        finding_id,
                        status,
                        fix_thread_id,
                    )
                    .map_err(|e| RpcError::new(e.to_string()))?
                    .ok_or_else(|| {
                        RpcError::with_code(
                            format!("Cyber finding not found: {finding_id}"),
                            "NOT_FOUND",
                        )
                    })
            })();
            RpcOutcome::Unary(res)
        }

        // --- Project Agents / Hubs (+ Library) ---
        m if m.starts_with("projectAgent.") => {
            RpcOutcome::Unary(crate::project_agent::handle(&state, m, payload).await)
        }

        other => RpcOutcome::Unary(Err(RpcError::with_code(
            format!("Unsupported feature RPC: {other}"),
            "METHOD_NOT_FOUND",
        ))),
    }
}

fn resolve_provider_auth_command(state: &AppState, instance_id: &str) -> Option<String> {
    let settings = state
        .settings_cache
        .read()
        .ok()
        .and_then(|g| g.clone());
    let provider_kind = settings
        .as_ref()
        .and_then(|s| s.get("providerInstances"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|inst| inst.get("id").and_then(Value::as_str) == Some(instance_id))
                .and_then(|inst| inst.get("provider").and_then(Value::as_str))
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| instance_id.to_string());

    let cmd = match provider_kind.as_str() {
        "claudeAgent" | "claude" => "claude auth login",
        "codex" => "codex login",
        "antigravity" | "gemini" => "agy auth login",
        "cursor" => "cursor-agent login",
        "opencode" => "opencode auth login",
        "copilot" => "gh auth login",
        _ => return None,
    };
    Some(cmd.to_string())
}

async fn run_flow_dag_async(
    state: Arc<AppState>,
    flow_id: String,
    project_id: String,
    spec: Value,
    model_selection: Value,
    runtime_mode: String,
) {
    let Some(nodes) = spec.get("nodes").and_then(Value::as_array).cloned() else {
        return;
    };
    if let Some(node) = nodes.into_iter().next() {
        // Re-check run status before launching the entry node (respects pause/cancel/killAll).
        let still_running = state
            .db
            .as_ref()
            .and_then(|db| db.lock().ok()?.get_flow_run_view(&flow_id).ok().flatten())
            .and_then(|v| {
                v.pointer("/run/status")
                    .and_then(Value::as_str)
                    .map(|s| s == "running")
            })
            .unwrap_or(false);
        if !still_running {
            return;
        }
        let node_id = node["id"].as_str().unwrap_or("step").to_string();
        let role = node["role"].as_str().unwrap_or("Agent").to_string();
        let prompt = node["prompt"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Execute flow step")
            .to_string();
        let thread_id = format!("flow-{}-{}-{}", &flow_id[..flow_id.len().min(12)], node_id, &Uuid::new_v4().to_string()[..6]);
        let now = now_iso();
        if let Some(db) = &state.db {
            if let Ok(guard) = db.lock() {
                let _ = guard.update_flow_node_status(&flow_id, &node_id, "running", Some(&thread_id));
            }
        }
        let create_cmd = json!({
            "type": "thread.create",
            "commandId": format!("flow-create-{flow_id}-{node_id}"),
            "threadId": thread_id,
            "projectId": project_id,
            "title": format!("[{role}] {node_id}"),
            "modelSelection": model_selection,
            "runtimeMode": runtime_mode,
            "interactionMode": "default",
            "createdAt": now,
        });
        let _ = crate::rpc::orchestration::dispatch_command(state.clone(), create_cmd).await;
        let turn_cmd = json!({
            "type": "thread.turn.start",
            "commandId": format!("flow-turn-{flow_id}-{node_id}"),
            "threadId": thread_id,
            "message": {
                "messageId": format!("flow-msg-{}", Uuid::new_v4()),
                "role": "user",
                "text": format!("Role: {role}\n\n{prompt}"),
                "attachments": [],
            },
            "modelSelection": model_selection,
            "runtimeMode": runtime_mode,
            "interactionMode": "default",
            "createdAt": now_iso(),
        });
        let dispatched = crate::rpc::orchestration::dispatch_command(state.clone(), turn_cmd).await;
        if dispatched.is_err() {
            if let Some(db) = &state.db {
                if let Ok(guard) = db.lock() {
                    let _ = guard.update_flow_node_status(&flow_id, &node_id, "failed", Some(&thread_id));
                    let _ = guard.update_flow_run_status(&flow_id, "failed", &now_iso());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state() -> (Arc<AppState>, std::path::PathBuf) {
        let tmp = std::env::temp_dir().join(format!("saint-feat-test-{}", Uuid::new_v4()));
        let mut cfg = crate::config::ServerConfig::from_env_and_args();
        cfg.base_dir = tmp.clone();
        cfg.state_dir = tmp.join("userdata");
        cfg.db_path = tmp.join("userdata").join("state.sqlite");
        cfg.settings_path = tmp.join("userdata").join("settings.json");
        cfg.keybindings_path = tmp.join("userdata").join("keybindings.json");
        cfg.attachments_dir = tmp.join("userdata").join("attachments");
        cfg.worktrees_dir = tmp.join("worktrees");
        cfg.logs_dir = tmp.join("userdata").join("logs");
        cfg.upstream_url = None;
        (Arc::new(AppState::from_config(cfg)), tmp)
    }

    async fn call_unary(state: &Arc<AppState>, method: &str, payload: Value) -> Result<Value, RpcError> {
        let (tx, _rx) = mpsc::channel(8);
        match handle(state.clone(), method, payload, "req-1".into(), tx).await {
            RpcOutcome::Unary(res) => res,
            RpcOutcome::Stream(_) => panic!("expected unary outcome for {method}"),
        }
    }

    #[tokio::test]
    async fn automation_runs_proposals_ledger_and_terminal_ack_work_against_sqlite() {
        let (state, tmp) = test_state();
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_project("p-1", "project", "Proj", tmp.to_str().unwrap(), None, "[]", false, None, &now, &now)
                .unwrap();
        }

        // Automation runNow / markRunRead / archiveRun / cancelRun / resolveProposal
        let created = call_unary(
            &state,
            "automation.create",
            json!({
                "projectId": "p-1",
                "name": "Nightly",
                "prompt": "Run checks",
                "schedule": { "type": "manual" },
                "modelSelection": { "provider": "codex", "model": "gpt-5.4", "options": { "reasoningEffort": "medium" } },
                "proposalState": "pending",
                "enabled": false,
            }),
        )
        .await
        .expect("create");
        let auto_id = created["id"].as_str().unwrap().to_string();

        let resolved = call_unary(
            &state,
            "automation.resolveProposal",
            json!({ "automationId": auto_id, "resolution": "accepted" }),
        )
        .await
        .expect("resolveProposal");
        assert_eq!(resolved["definition"]["proposalState"], "accepted");
        assert_eq!(resolved["definition"]["enabled"], true);

        let run_now = call_unary(&state, "automation.runNow", json!({ "automationId": auto_id }))
            .await
            .expect("runNow");
        let run_id = run_now["run"]["id"].as_str().unwrap().to_string();
        assert_eq!(run_now["run"]["status"], "running");

        let read_res = call_unary(
            &state,
            "automation.markRunRead",
            json!({ "runId": run_id, "unread": false }),
        )
        .await
        .expect("markRunRead");
        assert_eq!(read_res["run"]["result"]["unread"], false);

        let archived = call_unary(
            &state,
            "automation.archiveRun",
            json!({ "runId": run_id, "archived": true }),
        )
        .await
        .expect("archiveRun");
        assert!(archived["run"]["result"]["archivedAt"].is_string());

        let cancelled = call_unary(&state, "automation.cancelRun", json!({ "runId": run_id }))
            .await
            .expect("cancelRun");
        assert_eq!(cancelled["run"]["status"], "cancelled");

        // Ledger export + handle
        let handle_id = {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.append_ledger_event("flow.started", "user", Some("flow-1"), None, r#"{"ok":true}"#)
                .unwrap();
            db.put_ledger_handle(
                "note",
                "line1\nline2\nline3",
                "text/plain",
                "unit-test",
                "clean",
                "test",
            )
            .unwrap()
        };
        let exported = call_unary(&state, "ledger.export", json!({}))
            .await
            .expect("ledger.export");
        assert!(exported["jsonl"].as_str().unwrap().contains("flow.started"));

        let handle_res = call_unary(
            &state,
            "ledger.handle",
            json!({ "handle": handle_id, "fromLine": 2, "toLine": 2 }),
        )
        .await
        .expect("ledger.handle");
        assert_eq!(handle_res["handle"]["content"], "line2");
        assert_eq!(handle_res["handle"]["totalLines"], 3);

        // terminal.ackOutput rejects non-positive bytes and accepts valid positive acks
        let bad_ack = call_unary(
            &state,
            "terminal.ackOutput",
            json!({ "threadId": "t-1", "bytes": 0 }),
        )
        .await
        .expect_err("zero bytes rejected");
        assert_eq!(bad_ack.code.as_deref(), Some("INVALID_INPUT"));

        let ok_ack = call_unary(
            &state,
            "terminal.ackOutput",
            json!({ "threadId": "t-1", "terminalId": "default", "bytes": 256 }),
        )
        .await
        .expect("positive ack accepted");
        assert_eq!(ok_ack, Value::Null);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
