//! Native RPC handlers for `terminal.*`, `todo.*`, `automation.*`, `flow.*`,
//! `ledger.*`, `sap.*`, `cyberSecurity.*`, and `projectAgent.*`.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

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

pub(crate) fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn req_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            RpcError::with_code(format!("Missing required field: {key}"), "INVALID_INPUT")
        })
}

/// Revision of the persisted server settings envelope (`{ revision, settings }`), which the
/// TypeScript server stamped into every automation run's permission snapshot.
fn persisted_settings_revision(settings_path: &Path) -> u64 {
    std::fs::read_to_string(settings_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(|raw| raw.get("settings").is_some_and(Value::is_object))
        .and_then(|raw| raw.get("revision").and_then(Value::as_u64))
        .unwrap_or(0)
}

fn flow_templates() -> Vec<Value> {
    serde_json::from_str(include_str!("flow_templates.json")).expect("bundled Flow templates")
}

fn flow_previews() -> Value {
    let mut templates = flow_templates();
    for template in &mut templates {
        template.as_object_mut().unwrap().remove("edges");
        for node in template["nodes"].as_array_mut().unwrap() {
            node.as_object_mut()
                .unwrap()
                .retain(|key, _| matches!(key.as_str(), "id" | "role"));
        }
    }
    json!({"templates":templates})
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
            return Err(RpcError::new(
                "SchemaError: Expected \"flow-v1\" at [\"version\"]",
            ));
        }
        if !parsed
            .get("nodes")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            return Err(RpcError::new(
                "SchemaError: Expected non-empty array at [\"nodes\"]",
            ));
        }
        return Ok(parsed);
    }
    let missing = || RpcError::new("Pick a template and describe the goal.");
    let goal = payload["goal"]
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(missing)?;
    let mut template = flow_templates()
        .into_iter()
        .find(|t| t["id"] == payload["template"])
        .ok_or_else(missing)?;
    let mut nodes = template["nodes"].take();
    for node in nodes.as_array_mut().unwrap() {
        let model = &payload["nodeModels"][node["id"].as_str().unwrap()];
        node["prompt"] = json!(node["prompt"].as_str().unwrap().replace("{goal}", goal));
        if let Some(id) = node.as_object_mut().unwrap().remove("checked") {
            if let Some(cmd) = payload["gateCmd"].as_str().filter(|s| !s.trim().is_empty()) {
                node["mode"] = json!("auto_refix");
                node["maxRefix"] = json!(3);
                node["gate"] = json!({"id":id,"cmd":cmd,"protectedPaths":["test/**","tests/**"]});
            } else {
                node["mode"] = json!("gate_hold");
            }
        }
        if model.is_object() {
            validate_effort_value(model, "Flow node")?;
            node["provider"] = model["provider"].clone();
            node["model"] = model["model"].clone();
            if model["instanceId"].is_string() && model["instanceId"] != model["provider"] {
                node["instanceId"] = model["instanceId"].clone();
            }
            if model["options"].as_object().is_some_and(|o| !o.is_empty()) {
                node["options"] = model["options"].clone();
            }
        }
    }
    Ok(
        json!({"version":"flow-v1","name":goal.chars().take(120).collect::<String>(),"nodes":nodes,"edges":template["edges"]}),
    )
}

/// The desktop whose to-dos a request sees on a client-scoped server.
fn todo_scope(state: &AppState, client_scope: Option<&str>) -> Option<String> {
    crate::client_access::ownership_scope(state, client_scope)
}

/// TypeScript reports `TodoServiceError` messages as they are; a request that does not match
/// the contract is refused as invalid input.
fn todo_rpc_error(error: crate::todo_service::TodoError) -> RpcError {
    match error {
        crate::todo_service::TodoError::Invalid(message) => {
            RpcError::with_code(message, "INVALID_INPUT")
        }
        crate::todo_service::TodoError::Service(message) => RpcError::new(message),
    }
}

/// `todo.subscribe` (TypeScript `streamChanges` behind `scopeTodoEvents`): subscribes before
/// reading the snapshot so no change falls between them, and a scoped desktop sees only its
/// own to-dos and the deletion of one it was shown.
fn spawn_todo_stream(
    state: Arc<AppState>,
    scope: Option<String>,
    request_id: String,
    out_tx: mpsc::Sender<String>,
) -> RpcOutcome {
    let handle = tokio::spawn(async move {
        let mut rx = state.events.todos.subscribe();
        loop {
            let snapshot = match crate::todo_service::list(&state, scope.as_deref()) {
                Ok(todos) => todos,
                Err(error) => {
                    let _ = out_tx
                        .send(crate::rpc_ws::encode_exit_err(
                            &request_id,
                            &todo_rpc_error(error),
                        ))
                        .await;
                    return;
                }
            };
            let mut shown: std::collections::HashSet<String> = snapshot
                .iter()
                .filter_map(|todo| todo["id"].as_str().map(ToString::to_string))
                .collect();
            let chunk = json!({ "type": "snapshot", "todos": snapshot });
            if out_tx.send(encode_chunk(&request_id, chunk)).await.is_err() {
                return;
            }
            loop {
                let event = tokio::select! {
                    _ = out_tx.closed() => return,
                    event = rx.recv() => event,
                };
                let event: Value = match event {
                    Ok(event) => event,
                    // Missed changes: start over from a fresh snapshot.
                    Err(broadcast::error::RecvError::Lagged(_)) => break,
                    Err(broadcast::error::RecvError::Closed) => return,
                };
                let forward = match (scope.as_deref(), event["type"].as_str()) {
                    (None, _) => true,
                    (Some(scope), Some("todo-upserted")) => {
                        let mine = event["todo"]["ownerClientId"].as_str() == Some(scope);
                        if mine {
                            if let Some(id) = event["todo"]["id"].as_str() {
                                shown.insert(id.to_string());
                            }
                        }
                        mine
                    }
                    (Some(_), Some("todo-deleted")) => {
                        event["todoId"].as_str().is_some_and(|id| shown.remove(id))
                    }
                    (Some(_), _) => false,
                };
                if forward && out_tx.send(encode_chunk(&request_id, event)).await.is_err() {
                    return;
                }
            }
        }
    });
    RpcOutcome::Stream(handle)
}

fn spawn_filtered_project_agent_stream(
    state: Arc<AppState>,
    project_id: String,
    initial: Value,
    mut rx: broadcast::Receiver<Value>,
    request_id: String,
    out_tx: mpsc::Sender<String>,
) -> RpcOutcome {
    let handle = tokio::spawn(async move {
        if out_tx
            .send(encode_chunk(&request_id, initial))
            .await
            .is_err()
        {
            return;
        }
        loop {
            let event = tokio::select! {
                _ = out_tx.closed() => break,
                event = rx.recv() => event,
            };
            match event {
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
                    if event_project_id != Some(project_id.as_str()) {
                        continue;
                    }
                    if out_tx.send(encode_chunk(&request_id, item)).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    match crate::project_agent::subscribe_with_snapshot(&state, &project_id) {
                        Ok((snapshot, fresh)) => {
                            rx = fresh;
                            if out_tx
                                .send(encode_chunk(&request_id, snapshot))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(error) => {
                            let _ = out_tx
                                .send(crate::rpc_ws::encode_exit_err(&request_id, &error))
                                .await;
                            break;
                        }
                    }
                }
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
        "todo.subscribe" => spawn_todo_stream(
            state.clone(),
            crate::client_access::ownership_scope(&state, scope_ref),
            request_id,
            out_tx,
        ),
        "automation.subscribe" => {
            let (definitions, runs, memories) = state
                .db
                .as_ref()
                .and_then(|db| {
                    let g = db.lock().ok()?;
                    Some((
                        g.list_automations_full(None, false)
                            .ok()
                            .unwrap_or_default(),
                        g.list_automation_runs_json(None).ok().unwrap_or_default(),
                        g.list_automation_memories_json(None)
                            .ok()
                            .unwrap_or_default(),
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
            match crate::project_agent::subscribe_with_snapshot(&state, &project_id) {
                Ok((initial, rx)) => spawn_filtered_project_agent_stream(
                    state,
                    project_id,
                    initial,
                    rx,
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
                    env: if env_map.is_empty() {
                        None
                    } else {
                        Some(env_map)
                    },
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
            let cols = payload
                .get("cols")
                .and_then(Value::as_u64)
                .map(|v| v as u16);
            let rows = payload
                .get("rows")
                .and_then(Value::as_u64)
                .map(|v| v as u16);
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
                        if env_map.is_empty() {
                            None
                        } else {
                            Some(env_map)
                        },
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
        "todo.create" => RpcOutcome::Unary(
            crate::todo_service::decode_create(&payload)
                .and_then(|input| {
                    crate::todo_service::create(
                        &state,
                        &input,
                        todo_scope(&state, scope_ref).as_deref(),
                    )
                })
                .map_err(todo_rpc_error),
        ),
        "todo.list" => RpcOutcome::Unary(
            crate::todo_service::list(&state, todo_scope(&state, scope_ref).as_deref())
                .map(|todos| json!({ "todos": todos }))
                .map_err(todo_rpc_error),
        ),
        "todo.update" => RpcOutcome::Unary(
            crate::todo_service::decode_update(&payload)
                .and_then(|input| {
                    crate::todo_service::update(
                        &state,
                        &input,
                        todo_scope(&state, scope_ref).as_deref(),
                    )
                })
                .map_err(todo_rpc_error),
        ),
        "todo.delete" => RpcOutcome::Unary(req_str(&payload, "id").and_then(|id| {
            crate::todo_service::delete(&state, id.trim(), todo_scope(&state, scope_ref).as_deref())
                .map(|()| Value::Null)
                .map_err(todo_rpc_error)
        })),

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
                let model_selection = payload.get("modelSelection").ok_or_else(|| {
                    RpcError::new("Automation: Select a model and reasoning effort.")
                })?;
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
                    payload
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true)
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

                let db = state
                    .db
                    .as_ref()
                    .ok_or_else(|| RpcError::new("DB unavailable"))?;
                let guard = db
                    .lock()
                    .map_err(|_| RpcError::new("Database lock poisoned"))?;
                let now = now_iso();
                let next = super::schedule::next(&guard, &id, &schedule, &now, &now)?;
                let created = guard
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
                        next_run_at: next.filter(|_| enabled),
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
                let mut upd = AutomationUpdateParams {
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
                    next_run_at: None,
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
                let db = state
                    .db
                    .as_ref()
                    .ok_or_else(|| RpcError::new("DB unavailable"))?;
                let guard = db
                    .lock()
                    .map_err(|_| RpcError::new("Database lock poisoned"))?;
                if upd.schedule_json.is_some() || upd.enabled.is_some() {
                    let current = guard
                        .get_automation_json(id)
                        .map_err(|e| RpcError::new(e.to_string()))?
                        .ok_or_else(|| {
                            RpcError::with_code("Automation was not found.", "NOT_FOUND")
                        })?;
                    let now = now_iso();
                    let enabled = upd.enabled.unwrap_or(current["enabled"] == true);
                    let next = super::schedule::next(
                        &guard,
                        id,
                        payload.get("schedule").unwrap_or(&current["schedule"]),
                        &now,
                        &now,
                    )?;
                    upd.next_run_at = Some(next.filter(|_| enabled));
                }
                let updated = guard
                    .update_automation_full(id, &upd)
                    .map_err(|e| RpcError::new(e.to_string()))?
                    .ok_or_else(|| RpcError::with_code("Automation was not found.", "NOT_FOUND"))?;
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
                let db = state
                    .db
                    .as_ref()
                    .ok_or_else(|| RpcError::new("DB unavailable"))?;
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
                .and_then(|db| {
                    db.lock()
                        .ok()?
                        .get_automation_memory_json(id)
                        .ok()
                        .flatten()
                })
                .unwrap_or(Value::Null);
            RpcOutcome::Unary(Ok(memory))
        }
        "automation.runNow" => RpcOutcome::Unary(
            req_str(&payload, "automationId").and_then(|id| run_automation_now(&state, id)),
        ),
        "automation.cancelRun" => {
            let res: Result<Value, RpcError> = async {
                let run_id = req_str(&payload, "runId")?;
                let db = state
                    .db
                    .as_ref()
                    .ok_or_else(|| RpcError::new("DB unavailable"))?;
                let run = {
                    let guard = db
                        .lock()
                        .map_err(|_| RpcError::new("Database lock poisoned"))?;
                    let previous = guard
                        .get_automation_run_json(run_id)
                        .map_err(|e| RpcError::new(e.to_string()))?
                        .ok_or_else(|| {
                            RpcError::with_code("Automation run was not found.", "NOT_FOUND")
                        })?;
                    if !matches!(
                        previous["status"].as_str(),
                        Some("running" | "pending" | "claimed" | "waiting-for-approval")
                    ) {
                        return Ok(json!({"run":previous}));
                    }
                    guard
                        .cancel_automation_run(run_id)
                        .map_err(|e| RpcError::new(e.to_string()))?
                        .ok_or_else(|| {
                            RpcError::with_code("Automation run was not found.", "NOT_FOUND")
                        })?
                };
                if let (Some(tid), Some(mid)) =
                    (run["threadId"].as_str(), run["messageId"].as_str())
                {
                    let turn = interrupt_automation_message(&state, tid, mid).await?;
                    let mut data = json!({"threadId":tid,"createdAt":now_iso()});
                    if let Some(id) = turn {
                        data["turnId"] = json!(id);
                    }
                    super::orchestration::emit_domain_event(
                        &state,
                        "thread",
                        tid,
                        "thread.turn-interrupt-requested",
                        Some(&format!("automation:{run_id}:interrupt")),
                        data,
                    );
                }
                let _ = state.events.automations.send(json!({
                    "type": "run-upserted",
                    "run": run,
                }));
                Ok(json!({ "run": run }))
            }
            .await;
            RpcOutcome::Unary(res)
        }
        "automation.markRunRead" => {
            let res = (|| {
                let run_id = req_str(&payload, "runId")?;
                let unread = payload
                    .get("unread")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        RpcError::with_code("unread boolean is required", "INVALID_INPUT")
                    })?;
                let db = state
                    .db
                    .as_ref()
                    .ok_or_else(|| RpcError::new("DB unavailable"))?;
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
                let db = state
                    .db
                    .as_ref()
                    .ok_or_else(|| RpcError::new("DB unavailable"))?;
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
                let db = state
                    .db
                    .as_ref()
                    .ok_or_else(|| RpcError::new("DB unavailable"))?;
                let guard = db
                    .lock()
                    .map_err(|_| RpcError::new("Database lock poisoned"))?;
                let next = if resolution == "accepted" {
                    let current = guard
                        .get_automation_json(automation_id)
                        .map_err(|e| RpcError::new(e.to_string()))?
                        .ok_or_else(|| {
                            RpcError::with_code(
                                "Automation proposal is no longer pending.",
                                "CONFLICT",
                            )
                        })?;
                    let now = now_iso();
                    super::schedule::next(&guard, automation_id, &current["schedule"], &now, &now)?
                } else {
                    None
                };
                let def = guard
                    .resolve_automation_proposal(automation_id, resolution, next.as_deref())
                    .map_err(|e| RpcError::new(e.to_string()))?
                    .ok_or_else(|| {
                        RpcError::with_code("Automation proposal is no longer pending.", "CONFLICT")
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
                Ok((json!({ "definition": def }), def, resolution.to_string()))
            })();
            RpcOutcome::Unary(match res {
                Ok((result, def, resolution)) => {
                    publish_proposal_activity(&state, &def, &resolution).await;
                    Ok(result)
                }
                Err(err) => Err(err),
            })
        }

        // --- Flows & Ledger & SAP ---
        "flow.templates" => RpcOutcome::Unary(Ok(flow_previews())),
        "flow.list" => {
            let project_id = payload.get("projectId").and_then(Value::as_str);
            RpcOutcome::Unary(flow_db(&state).and_then(|db| {
                let mut runs = db.list_flow_runs_json().map_err(|e| RpcError::new(e.to_string()))?;
                if let Some(pid) = project_id {
                    runs.retain(|r| r["projectId"].as_str() == Some(pid));
                }
                Ok(json!({ "runs": runs }))
            }))
        }
        "flow.get" => {
            let flow_id = payload.get("flowId").and_then(Value::as_str).unwrap_or("");
            RpcOutcome::Unary(flow_db(&state).and_then(|db| {
                let view = db.get_flow_run_view(flow_id).map_err(|e| RpcError::new(e.to_string()))?;
                Ok(json!({ "view": view }))
            }))
        }
        "flow.start" => RpcOutcome::Unary(start_flow(&state, &payload).await),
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
                let rel = format!("flows/{}.yaml", flow_spec_slug(name));
                let full = crate::http_native::resolve_contained_path(Path::new(root), &rel)
                    .map_err(RpcError::new)?;
                if let Some(parent) = full.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let body = if yaml.ends_with('\n') {
                    yaml.to_string()
                } else {
                    format!("{yaml}\n")
                };
                std::fs::write(&full, body)
                    .map_err(|e| RpcError::new(format!("Could not write {rel}: {e}")))?;
                record_ledger(
                    &state,
                    "flow.spec_saved",
                    FLOW_USER,
                    None,
                    None,
                    json!({ "path": rel }),
                );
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
                specs.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
                Ok(json!({ "specs": specs }))
            })();
            RpcOutcome::Unary(res)
        }
        "flow.action" => RpcOutcome::Unary(apply_flow_action(&state, &payload).await),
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
            let res = ledger_signer(&state).and_then(|signer| {
                let (intact, count, broken_at_seq) = flow_db(&state)?
                    .verify_signed_ledger(&signer)
                    .map_err(|e| RpcError::new(e.to_string()))?;
                Ok(json!({
                    "intact": intact,
                    "count": count,
                    "brokenAtSeq": broken_at_seq,
                }))
            });
            RpcOutcome::Unary(res)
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
            let res = ledger_signer(&state).and_then(|signer| {
                let jsonl = flow_db(&state)?
                    .export_signed_ledger_jsonl(&signer)
                    .map_err(|e| RpcError::new(e.to_string()))?;
                Ok(json!({ "jsonl": jsonl }))
            });
            RpcOutcome::Unary(res)
        }
        "ledger.handle" => {
            let res = (|| {
                let handle = req_str(&payload, "handle")?;
                if !handle.split_once(':').is_some_and(|(prefix, key)| {
                    (1..=8).contains(&prefix.len())
                        && prefix.bytes().all(|b| b.is_ascii_lowercase())
                        && key.len() == 12
                        && key
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                }) {
                    return Err(RpcError::with_code(
                        "Invalid ledger handle.",
                        "INVALID_INPUT",
                    ));
                }
                let from_line = payload
                    .get("fromLine")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                let to_line = payload
                    .get("toLine")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                let db = state
                    .db
                    .as_ref()
                    .ok_or_else(|| RpcError::new("DB unavailable"))?;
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

        "sap.list" => RpcOutcome::Unary(
            req_str(&payload, "flowId")
                .and_then(|flow_id| crate::sap_bus::list(&state, flow_id).map_err(RpcError::new)),
        ),

        // --- Cyber Security ---
        "cyberSecurity.status" => {
            let project_id = payload
                .get("projectId")
                .and_then(Value::as_str)
                .unwrap_or("");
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
            // Like TypeScript, a project that was never assessed has no scanner rows.
            let scanners: Vec<Value> = if assessment.is_none() {
                Vec::new()
            } else {
                [
                    ("gitleaks", "Secrets"),
                    ("osv-scanner", "Dependencies"),
                    ("trivy", "Containers & IaC"),
                    ("hadolint", "Dockerfile"),
                    ("nuclei", "Templates"),
                ]
                .into_iter()
                .map(|(bin, category)| {
                    let path = saint_providers::generic_cli::resolve_binary_path(bin);
                    let available = path.is_some();
                    json!({
                        "id": bin,
                        "label": format!("{bin} ({category})"),
                        "status": if available { "pending" } else { "unavailable" },
                        "summary": if let Some(p) = path {
                            format!("Ready at {}", p.display())
                        } else {
                            format!("Install `{bin}` on PATH to enable {category} scanning.")
                        },
                        "findings": 0,
                        "attention": if available {
                            Value::Null
                        } else {
                            json!(format!("Install `{bin}` on PATH to run {category} checks."))
                        },
                    })
                })
                .collect()
            };
            RpcOutcome::Unary(Ok(json!({
                "assessment": assessment,
                "findings": findings,
                "scanners": scanners,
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
                let root_dir = root
                    .filter(|dir| std::path::Path::new(dir).is_dir())
                    .ok_or_else(|| {
                        RpcError::exception("CyberSecurityError", "This project has no folder to assess.")
                    })?;
                let scanned: Vec<FindingTuple> =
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
                    .map_err(|err| RpcError::new(err.to_string()))?;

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
                let db = state
                    .db
                    .as_ref()
                    .ok_or_else(|| RpcError::new("DB unavailable"))?;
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
                        RpcError::exception(
                            "CyberSecurityError",
                            "That finding no longer exists.",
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

async fn interrupt_automation_message(
    state: &AppState,
    thread: &str,
    message: &str,
) -> Result<Option<String>, RpcError> {
    state
        .turn_runtime
        .remove_queued_message(thread, message)
        .await;
    let turn = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("DB unavailable"))?
        .lock()
        .map_err(|_| RpcError::new("Database lock poisoned"))?
        .automation_turn_id(thread, message)
        .map_err(|e| RpcError::new(e.to_string()))?;
    if let Some(id) = turn.as_deref() {
        state
            .turn_runtime
            .cancel_matching_turn(state, thread, Some(id))
            .await;
    }
    Ok(turn)
}

fn publish_finished_run(state: &AppState, db: &saint_sqlite::SqliteStore, run: Value) {
    let _ = state
        .events
        .automations
        .send(json!({"type":"run-upserted","run":run}));
    if let Some(id) = run["automationId"].as_str() {
        if let Ok(Some(def)) = db.get_automation_json(id) {
            let _ = state
                .events
                .automations
                .send(json!({"type":"definition-upserted","definition":def}));
        }
    }
}

pub(super) fn settle_automation_turns(state: &AppState, thread: Option<&str>) {
    let Some(db) = state.db.as_ref() else {
        return;
    };
    let Ok(db) = db.lock() else {
        return;
    };
    match db.settle_automation_turns(thread) {
        Ok(runs) => {
            for run in runs {
                publish_finished_run(state, &db, run);
            }
        }
        Err(err) => tracing::warn!(%err,"Could not settle automation turns"),
    }
}

const AUTOMATION_CANCELLED_BEFORE_WORKTREE: &str =
    "Automation run was cancelled before creating the automation worktree.";

/// Starts one run of an automation now (`automation.runNow`): records the run, then creates
/// the thread if needed and dispatches the prompt turn in the background.
pub(crate) fn run_automation_now(
    state: &Arc<AppState>,
    automation_id: &str,
) -> Result<Value, RpcError> {
    start_automation(state, automation_id, None)
}

fn start_automation(
    state: &Arc<AppState>,
    automation_id: &str,
    due: Option<&str>,
) -> Result<Value, RpcError> {
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("DB unavailable"))?;
    let guard = db.lock().unwrap();
    let def = guard
        .get_automation_json(automation_id)
        .map_err(|e| RpcError::new(e.to_string()))?
        .ok_or_else(|| RpcError::with_code("Automation was not found.", "NOT_FOUND"))?;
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
    let empty_prompt = def["prompt"].as_str().map_or(true, |p| p.trim().is_empty());
    // Coordinator wake tests drive projected turns directly, without spawning a provider.
    let simulated_heartbeat = cfg!(test) && empty_prompt && def["mode"] == "heartbeat";
    if empty_prompt && !simulated_heartbeat {
        return Err(RpcError::with_code(
            "Automation prompt is required.",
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
    let thread_id = target_thread.unwrap_or_else(|| format!("automation:{run_id}:thread"));
    let msg_id = format!("automation:{run_id}:message");
    let create_cmd_id = format!("automation:{run_id}:thread-create");
    let turn_cmd_id = format!("automation:{run_id}:turn-start");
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
        "settingsRevision": persisted_settings_revision(&state.config.settings_path),
        "modelSelection": def["modelSelection"],
        "completionPolicyVersion": def["completionPolicyVersion"].as_u64().unwrap_or(1),
        "iterationNumber": iteration_num,
        "runtimeMode": runtime_mode,
        "interactionMode": def["interactionMode"],
        "worktreeMode": def["worktreeMode"],
        "allowedCapabilities": caps,
        "createdAt": now_iso(),
    });
    let mut skip = false;
    let next;
    let occurrence = if let Some(now) = due {
        let planned = def["nextRunAt"]
            .as_str()
            .filter(|at| *at <= now && def["enabled"] == true)
            .ok_or_else(|| RpcError::new("Schedule is no longer due."))?;
        if guard
            .disable_exhausted_automation(automation_id)
            .map_err(|e| RpcError::new(e.to_string()))?
        {
            if let Ok(Some(def)) = guard.get_automation_json(automation_id) {
                let _ = state
                    .events
                    .automations
                    .send(json!({"type":"definition-upserted","definition":def}));
            }
            return Err(RpcError::new("Maximum automation iterations reached."));
        }
        skip = planned < now && def["misfirePolicy"] == "skip";
        let slot = if def["misfirePolicy"] == "run-latest" {
            now
        } else {
            planned
        };
        next = super::schedule::next(&guard, automation_id, &def["schedule"], slot, now)?;
        Some((planned, slot, next.as_deref()))
    } else {
        None
    };
    let run = guard
        .create_automation_run(
            &run_id,
            automation_id,
            project_id,
            (!skip).then_some(thread_id.as_str()),
            occurrence,
            if skip { "skipped" } else { "running" },
            (!skip).then_some(create_cmd_id.as_str()),
            (!skip).then_some(turn_cmd_id.as_str()),
            (!skip).then_some(msg_id.as_str()),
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

    if skip || simulated_heartbeat {
        return Ok(json!({"run":run}));
    }
    let memory = guard
        .get_automation_memory_json(automation_id)
        .map_err(|e| RpcError::new(format!("Failed to load automation memory. {e}")))?;
    let last_run_at = guard
        .latest_finished_automation_run_at(automation_id)
        .map_err(|e| RpcError::new(format!("Failed to load automation run history. {e}")))?;
    let auto_prompt = automation_envelope::build(
        &def,
        &run,
        memory
            .as_ref()
            .and_then(|m| m["content"].as_str())
            .unwrap_or_default(),
        last_run_at.as_deref(),
    );
    // Dispatch the real thread creation + turn start asynchronously.
    let state_exec = state.clone();
    let auto_name = def["name"].as_str().unwrap_or("Automation").to_string();
    // TypeScript `AutomationService`: a dedicated thread outlives the run and keeps the
    // automation's name; a per-run thread is titled for its occurrence and marked so the
    // sidebar can hide it.
    let owns_thread = mode == "dedicated";
    let auto_title = if owns_thread {
        auto_name.clone()
    } else {
        format!("{auto_name} - {}", now_iso())
    };
    let auto_model = def["modelSelection"].clone();
    let auto_runtime_mode = runtime_mode.to_string();
    let auto_interaction_mode = def["interactionMode"]
        .as_str()
        .unwrap_or("default")
        .to_string();
    let auto_project_id = project_id.to_string();
    let auto_definition = def.clone();
    let auto_thread_id = thread_id.clone();
    let create_cmd_owned = create_cmd_id.clone();
    let turn_cmd_owned = turn_cmd_id.clone();
    let msg_id_owned = msg_id.clone();
    tokio::spawn(async move {
        let status = || -> Result<Value, RpcError> {
            let db = state_exec
                .db
                .as_ref()
                .ok_or_else(|| RpcError::new("DB unavailable"))?
                .lock()
                .map_err(|_| RpcError::new("Database lock poisoned"))?;
            db.get_automation_run_json(&run_id)
                .map_err(|e| RpcError::new(e.to_string()))?
                .ok_or_else(|| RpcError::new("Automation run missing"))
        };
        let dispatched: Result<(), RpcError> = async {
            if status()?["status"] != "running" {
                return Ok(());
            }
            if needs_thread_create {
                let project = state_exec
                    .db
                    .as_ref()
                    .and_then(|db| db.lock().ok()?.get_project_json(&auto_project_id).ok()?)
                    .ok_or_else(|| RpcError::new("Project was not found."))?;
                let root = PathBuf::from(project["workspaceRoot"].as_str().unwrap_or_default());
                let still_running = || status().map(|run| run["status"] == "running");
                let environment =
                    automation_environment::resolve(&state_exec, &auto_definition, &root, || {
                        match still_running() {
                            Ok(true) => Ok(()),
                            Ok(false) => Err(AUTOMATION_CANCELLED_BEFORE_WORKTREE.to_string()),
                            Err(err) => Err(err.message),
                        }
                    })
                    .await;
                let environment = match environment {
                    Ok(environment) => environment,
                    Err(message) if message == AUTOMATION_CANCELLED_BEFORE_WORKTREE => {
                        return Ok(());
                    }
                    Err(message) => return Err(RpcError::new(message)),
                };
                if !still_running()? {
                    automation_environment::cleanup(
                        &root,
                        &environment,
                        "cancelled-before-thread-create",
                    )
                    .await;
                    return Ok(());
                }
                if let Some(path) = environment.worktree_path.as_deref() {
                    if let Err(err) = automation_environment::run_setup_script(
                        &project["scripts"],
                        Path::new(path),
                    )
                    .await
                    {
                        automation_environment::cleanup(&root, &environment, "setup-failed").await;
                        return Err(RpcError::new(format!(
                            "Automation worktree setup failed: {err}"
                        )));
                    }
                }
                let mut create_cmd = json!({
                    "type": "thread.create",
                    "commandId": create_cmd_owned,
                    "threadId": auto_thread_id,
                    "projectId": auto_project_id,
                    "title": auto_title,
                    "creationSource": (!owns_thread).then_some("automation_run"),
                    "modelSelection": auto_model,
                    "runtimeMode": auto_runtime_mode,
                    "interactionMode": auto_interaction_mode,
                    "createdAt": now_iso(),
                });
                environment.apply(&mut create_cmd);
                if let Err(err) =
                    crate::rpc::orchestration::dispatch_command(state_exec.clone(), create_cmd)
                        .await
                {
                    automation_environment::cleanup(&root, &environment, "thread-create-failed")
                        .await;
                    return Err(err);
                }
            }
            if status()?["status"] == "running" {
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
                    // Marks the turn as automation-started (TypeScript
                    // `AutomationService`), which coordinator check-ins read.
                    "dispatchOrigin": "automation",
                    "createdAt": now_iso(),
                });
                crate::rpc::orchestration::dispatch_command(state_exec.clone(), turn_cmd).await?;
                if status()?["status"] == "cancelled" {
                    interrupt_automation_message(&state_exec, &auto_thread_id, &msg_id_owned)
                        .await?;
                }
            }
            Ok(())
        }
        .await;
        if let Err(err) = dispatched {
            tracing::warn!(%run_id,error=%err.message,"Automation dispatch failed");
            if let Some(db) = state_exec.db.as_ref().and_then(|db| db.lock().ok()) {
                match db.finish_automation_run(&run_id, None, "failed", Some(&err.message)) {
                    Ok(Some(run)) => publish_finished_run(&state_exec, &db, run),
                    Ok(None) => {}
                    Err(err) => tracing::warn!(%err,"Could not persist dispatch failure"),
                }
            }
        }
    });

    Ok(json!({ "run": run }))
}

/// Background scheduler that polls due enabled automations every 30s and triggers runs.
pub fn spawn_automation_scheduler(state: AppState) {
    // Started here because main.rs only starts this scheduler: flows left running before a
    // restart resume watching their node threads (TypeScript `FlowService.startReactor`).
    spawn_flow_recovery(Arc::new(state.clone()));
    spawn_flow_clock(Arc::new(state.clone()));
    // Hub coordinators wake on their workers' settled events through the heartbeat
    // automation (TypeScript `ProjectAgentReactor`).
    crate::project_agent::wake::spawn_wake_reactor(Arc::new(state.clone()));
    // Inactive threads are archived and managed worktrees pruned five minutes after
    // startup, then daily (TypeScript `startThreadRetentionJob`).
    crate::thread_retention::spawn_retention_job(&state);
    // Deleted threads a crash or an older build left unpurged (TypeScript
    // `ThreadDeletionReactor` startup sweep).
    crate::thread_purge::spawn_startup_sweep(&state);
    // Thread creations a restart interrupted are failed or compensated (TypeScript
    // `recoverInterruptedAgentGatewayOperations`).
    let recovery_state = Arc::new(state.clone());
    tokio::spawn(async move {
        crate::agent_gateway::recover_interrupted_creations(&recovery_state).await;
        crate::agent_gateway::spawn_completion_delivery(recovery_state.clone());
        // Hub work queues start their admitted items once interrupted creations settled
        // (TypeScript `hubGateway.tick` every second).
        crate::agent_gateway::spawn_hub_work_queue(recovery_state);
    });
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Skip immediate tick on startup so initial hydration finishes first.
        interval.tick().await;
        loop {
            interval.tick().await;
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            settle_automation_turns(&state, None);
            let due_ids: Vec<String> = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_automations(None).ok())
                .unwrap_or_default()
                .into_iter()
                .filter(|a| {
                    a.enabled
                        && a.archived_at.is_none()
                        && a.next_run_at
                            .as_deref()
                            .is_some_and(|next| !next.is_empty() && next <= now.as_str())
                })
                .map(|a| a.automation_id)
                .collect();
            for aid in due_ids {
                let st = Arc::new(state.clone());
                if let Err(err) = start_automation(&st, &aid, Some(&now)) {
                    tracing::warn!(error=%err.message,"Scheduled automation could not start");
                }
            }
        }
    });
}

fn resolve_provider_auth_command(state: &AppState, instance_id: &str) -> Option<String> {
    let settings = state.settings_cache.read().ok().and_then(|g| g.clone());
    let provider_kind = settings
        .as_ref()
        .and_then(|s| s.get("providerInstances"))
        .and_then(Value::as_object)
        .and_then(|map| map.get(instance_id))
        .and_then(|inst| {
            inst.get("driver")
                .or_else(|| inst.get("provider"))
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| instance_id.to_string());

    let cmd = match provider_kind.as_str() {
        "claudeAgent" | "claude" => "claude",
        "codex" => "codex login",
        "antigravity" | "gemini" => "agy",
        "cursor" => "cursor-agent login",
        "opencode" => "opencode auth login",
        "copilot" => "gh auth login",
        _ => return None,
    };
    Some(cmd.to_string())
}

// ---------------------------------------------------------------------------
// Flow engine: the scheduler, node turn handling, and run controls of the
// TypeScript `FlowService`, persisted in `flow_runs` / `flow_nodes` and recorded
// in the signed ledger.
// ---------------------------------------------------------------------------

const FLOW_DEFAULT_MAX_REFIX: u64 = 3;
const FLOW_DEFAULT_MAX_PARALLEL: usize = 3;
const FLOW_DEFAULT_BREAKER_FAILURES: u64 = 3;
const FLOW_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(750);
/// Watch polls between spend checks: about three seconds.
const FLOW_USAGE_POLLS: u32 = 4;
const FLOW_ACTOR: &str = "saint";
const FLOW_USER: &str = "user";

mod automation_envelope;
pub(crate) mod automation_environment;
pub(crate) mod flow_gate;

/// One lock for every flow mutation, as in the TypeScript service.
static FLOW_MUTATIONS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn ledger_signer(state: &AppState) -> Result<saint_sqlite::repo_features::LedgerSigner, RpcError> {
    saint_sqlite::repo_features::LedgerSigner::load_or_create(
        &state.config.state_dir.join("secrets"),
    )
    .map_err(RpcError::new)
}

/// Appends one signed ledger event (TypeScript `Ledger.append`).
pub(crate) fn append_ledger(
    state: &AppState,
    kind: &str,
    actor: &str,
    flow_id: Option<&str>,
    node_id: Option<&str>,
    payload: &Value,
) -> Result<(), RpcError> {
    let signer = ledger_signer(state)?;
    flow_db(state)?
        .append_signed_ledger_event(&signer, kind, actor, flow_id, node_id, payload)
        .map(|_| ())
        .map_err(|e| RpcError::new(e.to_string()))
}

/// Appends one signed ledger event; a ledger failure is logged, never fatal to the caller.
fn record_ledger(
    state: &AppState,
    kind: &str,
    actor: &str,
    flow_id: Option<&str>,
    node_id: Option<&str>,
    payload: Value,
) {
    if state.db.is_none() {
        return;
    }
    if let Err(err) = append_ledger(state, kind, actor, flow_id, node_id, &payload) {
        tracing::warn!(error = %err.message, %kind, "could not write the flow ledger");
    }
}

struct FlowState {
    run: Value,
    nodes: Vec<Value>,
    approved_edges: Vec<String>,
}

impl FlowState {
    fn node(&self, node_id: &str) -> Option<&Value> {
        self.nodes
            .iter()
            .find(|n| n["nodeId"].as_str() == Some(node_id))
    }
    fn require_node(&self, node_id: &str) -> Result<&Value, RpcError> {
        self.node(node_id)
            .ok_or_else(|| RpcError::new(format!("No node \"{node_id}\" in this flow.")))
    }
    fn spec_node(&self, node_id: &str) -> Value {
        self.run["spec"]["nodes"]
            .as_array()
            .and_then(|nodes| nodes.iter().find(|n| n["id"].as_str() == Some(node_id)))
            .cloned()
            .unwrap_or(Value::Null)
    }
}

fn flow_db(
    state: &AppState,
) -> Result<std::sync::MutexGuard<'_, saint_sqlite::SqliteStore>, RpcError> {
    state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("DB unavailable"))?
        .lock()
        .map_err(|_| RpcError::new("Database lock poisoned"))
}

fn load_flow(state: &AppState, flow_id: &str) -> Result<FlowState, RpcError> {
    let view = flow_db(state)?
        .get_flow_run_view(flow_id)
        .map_err(|e| RpcError::new(e.to_string()))?
        .ok_or_else(|| RpcError::new("Flow not found."))?;
    Ok(FlowState {
        run: view["run"].clone(),
        nodes: view["nodes"].as_array().cloned().unwrap_or_default(),
        approved_edges: view["approvedEdges"]
            .as_array()
            .map(|edges| {
                edges
                    .iter()
                    .filter_map(|e| e.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    })
}

fn merge_patch(record: &Value, patch: Value) -> Value {
    let mut next = record.clone();
    if let (Some(obj), Value::Object(patch)) = (next.as_object_mut(), patch) {
        obj.extend(patch);
        let revision = obj.get("revision").and_then(Value::as_i64).unwrap_or(0) + 1;
        obj.insert("revision".into(), json!(revision));
        obj.insert("updatedAt".into(), json!(now_iso()));
    }
    next
}

fn save_flow_run(state: &AppState, run: &Value, patch: Value) -> Result<Value, RpcError> {
    let next = merge_patch(run, patch);
    flow_db(state)?
        .upsert_flow_run(
            next["id"].as_str().unwrap_or_default(),
            next["projectId"].as_str().unwrap_or_default(),
            next["status"].as_str().unwrap_or("running"),
            next["revision"].as_i64().unwrap_or(0),
            &next.to_string(),
        )
        .map_err(|e| RpcError::new(e.to_string()))?;
    Ok(next)
}

fn save_flow_node(state: &AppState, node: &Value, patch: Value) -> Result<Value, RpcError> {
    let next = merge_patch(node, patch);
    flow_db(state)?
        .upsert_flow_node(
            next["flowId"].as_str().unwrap_or_default(),
            next["nodeId"].as_str().unwrap_or_default(),
            next["status"].as_str().unwrap_or("pending"),
            next["threadId"].as_str(),
            next["revision"].as_i64().unwrap_or(0),
            &next.to_string(),
        )
        .map_err(|e| RpcError::new(e.to_string()))?;
    Ok(next)
}

/// Longest-path depth of each node (TypeScript `flowNodeDepths`); `None` on a cycle.
fn flow_node_depths(spec: &Value) -> Option<std::collections::HashMap<String, u64>> {
    use std::collections::{HashMap, HashSet};
    fn depth_of(
        id: &str,
        incoming: &HashMap<String, Vec<String>>,
        depths: &mut HashMap<String, u64>,
        visiting: &mut HashSet<String>,
    ) -> Option<u64> {
        if let Some(known) = depths.get(id) {
            return Some(*known);
        }
        if !visiting.insert(id.to_string()) {
            return None;
        }
        let mut depth = 0;
        for parent in incoming.get(id).cloned().unwrap_or_default() {
            depth = depth.max(depth_of(&parent, incoming, depths, visiting)? + 1);
        }
        visiting.remove(id);
        depths.insert(id.to_string(), depth);
        Some(depth)
    }
    let nodes = spec["nodes"].as_array()?;
    let mut incoming: HashMap<String, Vec<String>> = nodes
        .iter()
        .filter_map(|n| n["id"].as_str().map(|id| (id.to_string(), Vec::new())))
        .collect();
    for edge in spec["edges"].as_array().into_iter().flatten() {
        if let (Some(from), Some(to)) = (edge["from"].as_str(), edge["to"].as_str()) {
            if let Some(list) = incoming.get_mut(to) {
                list.push(from.to_string());
            }
        }
    }
    let mut depths = HashMap::new();
    let mut visiting = HashSet::new();
    for node in nodes {
        depth_of(node["id"].as_str()?, &incoming, &mut depths, &mut visiting)?;
    }
    Some(depths)
}

/// Deterministic node thread id (TypeScript `flowNodeThreadId`:
/// `flow-` + first 32 hex of sha256(canonicalJson({attempt, flowId, nodeId}))).
fn flow_node_thread_id(flow_id: &str, node_id: &str, attempt: u64) -> String {
    use sha2::Digest as _;
    let canonical = format!(
        "{{\"attempt\":{attempt},\"flowId\":{},\"nodeId\":{}}}",
        Value::from(flow_id),
        Value::from(node_id)
    );
    let digest = hex::encode(sha2::Sha256::digest(canonical.as_bytes()));
    format!("flow-{}", &digest[..32])
}

fn render_flow_node_prompt(
    run: &Value,
    spec_node: &Value,
    incoming: &[(String, Value)],
    continuation: Option<&str>,
) -> String {
    let node_id = spec_node["id"].as_str().unwrap_or("step");
    let mut lines = vec![
        format!(
            "You are the \"{}\" step ({node_id}) of the Saint flow \"{}\".",
            spec_node["role"].as_str().unwrap_or("Agent"),
            run["spec"]["name"].as_str().unwrap_or("Flow"),
        ),
        String::new(),
        spec_node["prompt"].as_str().unwrap_or_default().to_string(),
    ];
    if !incoming.is_empty() {
        lines.extend([
            String::new(),
            "Handoffs from the steps before you:".into(),
            String::new(),
        ]);
        for (from, handoff) in incoming {
            lines.push(if handoff.is_null() {
                format!(
                    "⟦saint handoff⟧ from={from} to={node_id}\n(no structured handoff; read {from}'s thread if you need its result)"
                )
            } else {
                format!("⟦saint handoff⟧ from={from} to={node_id}\n{handoff}")
            });
        }
    }
    if let Some(cmd) = spec_node.pointer("/gate/cmd").and_then(Value::as_str) {
        lines.extend([
            String::new(),
            format!(
                "Saint runs the gate `{cmd}` itself after you finish; do not report it as passed."
            ),
        ]);
    }
    if let Some(snapshot) = continuation {
        lines.extend([
            String::new(),
            "You continue an earlier session of this step:".into(),
            String::new(),
            snapshot.to_string(),
        ]);
    }
    lines.extend([
        String::new(),
        "When you are done, call `saint_flow_done` with a handoff for the next step (target, change, constraints, ownership, acceptance, refs, open questions).".into(),
    ]);
    lines.join("\n")
}

fn render_flow_refix_message(attempt: u64, max_attempts: u64, failure: &str) -> String {
    [
        format!(
            "⟦saint refix {attempt}/{max_attempts}⟧ Your step did not pass. Fix the cause, not the check."
        ),
        String::new(),
        failure.to_string(),
        String::new(),
        "Do not edit the gate or its tests to make it pass; Saint flags edits to protected paths."
            .into(),
    ]
    .join("\n")
}

#[derive(Debug, Clone, PartialEq)]
enum FlowStep {
    Promote(String),
    Spawn(String),
    AwaitEdge { from: String, to: String },
    Complete,
    Fail(String),
}

/// TypeScript `budgetOverrun`: why the run is over its token, tool-call or sub-agent budget.
fn flow_budget_overrun(budget: &Value, usage: &Value) -> Option<String> {
    if !usage.is_object() {
        return None;
    }
    let tokens: i64 = usage["tokensByThread"]
        .as_object()
        .map_or(0, |m| m.values().filter_map(Value::as_i64).sum());
    let tool_calls = usage["toolCalls"].as_i64().unwrap_or(0);
    let sub_agents = usage["subAgents"].as_i64().unwrap_or(0);
    if let Some(max) = budget["maxTokens"].as_i64().filter(|max| tokens > *max) {
        return Some(format!(
            "Token budget of {} exceeded ({}).",
            group_thousands(max),
            group_thousands(tokens)
        ));
    }
    if let Some(max) = budget["maxToolCalls"]
        .as_i64()
        .filter(|max| tool_calls > *max)
    {
        return Some(format!(
            "Tool-call budget of {max} exceeded ({tool_calls})."
        ));
    }
    if let Some(max) = budget["maxSubAgents"]
        .as_i64()
        .filter(|max| sub_agents > *max)
    {
        return Some(format!(
            "Sub-agent budget of {max} exceeded ({sub_agents})."
        ));
    }
    None
}

/// `toLocaleString("en-US")` for an integer: `1234567` → `1,234,567`.
fn group_thousands(value: i64) -> String {
    let digits = value.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if value < 0 { format!("-{out}") } else { out }
}

/// Recomputes the run's spend from the threads it ran on and saves it when it changed
/// (TypeScript `noteUsage`/`flushUsage`). Counting from the stored activities, rather than
/// from a buffer of live events, keeps the spend right across restarts. Returns whether it
/// changed. Callers hold `FLOW_MUTATIONS`.
fn refresh_flow_usage(state: &AppState, flow_id: &str) -> Result<bool, RpcError> {
    let rows = flow_db(state)?
        .flow_thread_usage(flow_id)
        .map_err(|e| RpcError::new(e.to_string()))?;
    let fs = load_flow(state, flow_id)?;
    let stored = &fs.run["usage"];
    let mut tokens_by_thread = stored["tokensByThread"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let (mut tool_calls, mut sub_agents) = (0_i64, 0_i64);
    for (thread_id, tokens, tools, subs) in rows {
        if let Some(tokens) = tokens {
            let previous = tokens_by_thread
                .get(&thread_id)
                .and_then(Value::as_i64)
                .unwrap_or(0);
            tokens_by_thread.insert(thread_id, json!(previous.max(tokens)));
        }
        tool_calls += tools;
        sub_agents += subs;
    }
    // Counts never go down: a thread deleted since keeps the spend it already made.
    tool_calls = tool_calls.max(stored["toolCalls"].as_i64().unwrap_or(0));
    sub_agents = sub_agents.max(stored["subAgents"].as_i64().unwrap_or(0));
    if !stored.is_object() && tokens_by_thread.is_empty() && tool_calls == 0 && sub_agents == 0 {
        return Ok(false);
    }
    let usage = json!({
        "tokensByThread": tokens_by_thread,
        "toolCalls": tool_calls,
        "subAgents": sub_agents,
    });
    if *stored == usage {
        return Ok(false);
    }
    save_flow_run(state, &fs.run, json!({ "usage": usage }))?;
    Ok(true)
}

/// TypeScript `decideFlow`.
fn decide_flow(run: &Value, nodes: &[Value], approved_edges: &[String]) -> Vec<FlowStep> {
    if run["status"].as_str() != Some("running") {
        return Vec::new();
    }
    let spec = &run["spec"];
    let breaker = spec
        .pointer("/budget/breakerFailures")
        .and_then(Value::as_u64)
        .unwrap_or(FLOW_DEFAULT_BREAKER_FAILURES);
    let failures = run["consecutiveFailures"].as_u64().unwrap_or(0);
    if failures >= breaker {
        return vec![FlowStep::Fail(format!(
            "Circuit breaker: {failures} failures in a row."
        ))];
    }
    if let Some(wall_ms) = spec.pointer("/budget/wallMs").and_then(Value::as_i64) {
        let elapsed_ms = run["createdAt"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map_or(0, |t| {
                (Utc::now() - t.with_timezone(&Utc)).num_milliseconds()
            });
        if elapsed_ms > wall_ms {
            return vec![FlowStep::Fail(format!(
                "Time budget of {} min exceeded.",
                (wall_ms + 30_000) / 60_000
            ))];
        }
    }
    if let Some(reason) = flow_budget_overrun(&spec["budget"], &run["usage"]) {
        return vec![FlowStep::Fail(reason)];
    }
    let spec_nodes: Vec<&str> = spec["nodes"]
        .as_array()
        .map(|n| n.iter().filter_map(|n| n["id"].as_str()).collect())
        .unwrap_or_default();
    let edges: Vec<&Value> = spec["edges"]
        .as_array()
        .map(|e| e.iter().collect())
        .unwrap_or_default();
    let status_of = |id: &str| -> String {
        nodes
            .iter()
            .find(|n| n["nodeId"].as_str() == Some(id))
            .and_then(|n| n["status"].as_str())
            .unwrap_or("pending")
            .to_string()
    };
    if spec_nodes.iter().all(|id| status_of(id) == "settled") {
        return vec![FlowStep::Complete];
    }
    let mut actions = Vec::new();
    let mut ready = Vec::new();
    for id in &spec_nodes {
        let current = status_of(id);
        if current == "ready" {
            ready.push((*id).to_string());
            continue;
        }
        if current != "pending" {
            continue;
        }
        let incoming: Vec<&Value> = edges
            .iter()
            .copied()
            .filter(|e| e["to"].as_str() == Some(id))
            .collect();
        if !incoming
            .iter()
            .all(|e| status_of(e["from"].as_str().unwrap_or_default()) == "settled")
        {
            continue;
        }
        let unapproved: Vec<(String, String)> = incoming
            .iter()
            .map(|e| {
                (
                    e["from"].as_str().unwrap_or_default().to_string(),
                    e["to"].as_str().unwrap_or_default().to_string(),
                    e["policy"].as_str() == Some("hold"),
                )
            })
            .filter(|(from, to, hold)| *hold && !approved_edges.contains(&format!("{from}->{to}")))
            .map(|(from, to, _)| (from, to))
            .collect();
        if !unapproved.is_empty() {
            for (from, to) in unapproved {
                actions.push(FlowStep::AwaitEdge { from, to });
            }
            continue;
        }
        actions.push(FlowStep::Promote((*id).to_string()));
        ready.push((*id).to_string());
    }
    let max_parallel = spec
        .pointer("/budget/maxParallel")
        .and_then(Value::as_u64)
        .map_or(FLOW_DEFAULT_MAX_PARALLEL, |n| {
            usize::try_from(n).unwrap_or(usize::MAX)
        });
    let active = spec_nodes
        .iter()
        .filter(|id| matches!(status_of(id).as_str(), "running" | "gating"))
        .count();
    for id in ready.into_iter().take(max_parallel.saturating_sub(active)) {
        actions.push(FlowStep::Spawn(id));
    }
    let stuck = actions.is_empty()
        && active == 0
        && !spec_nodes
            .iter()
            .any(|id| matches!(status_of(id).as_str(), "needs_you" | "blocked"));
    if stuck {
        return vec![FlowStep::Fail(
            "No node can run: an upstream node failed.".to_string(),
        )];
    }
    actions
}

#[derive(Debug, Clone, PartialEq)]
enum NodeDecision {
    Settle,
    Refix {
        failure: String,
    },
    NeedsYou {
        reason: String,
        counts_as_failure: bool,
    },
    Fail {
        reason: String,
    },
}

/// TypeScript `decideNodeAfterTurn` for turn outcomes (`Err` carries the failure reason).
fn decide_node_after_turn(
    mode: Option<&str>,
    attempts: u64,
    max_refix: Option<u64>,
    outcome: Result<(), String>,
) -> NodeDecision {
    let mode = mode.unwrap_or("manual");
    let automatic = matches!(mode, "auto_refix" | "autopilot");
    let can_refix = automatic && attempts <= max_refix.unwrap_or(FLOW_DEFAULT_MAX_REFIX);
    match outcome {
        Err(reason) if can_refix => NodeDecision::Refix { failure: reason },
        Err(reason) if mode == "manual" => NodeDecision::Fail { reason },
        Err(reason) => NodeDecision::NeedsYou {
            reason,
            counts_as_failure: true,
        },
        Ok(()) if mode == "gate_hold" => NodeDecision::NeedsYou {
            reason: "Waiting for review.".to_string(),
            counts_as_failure: false,
        },
        Ok(()) => NodeDecision::Settle,
    }
}

fn flow_node_model_selection(run: &Value, spec_node: &Value, node: &Value) -> Value {
    if node["modelOverride"].is_object() {
        return node["modelOverride"].clone();
    }
    if spec_node["model"].is_string() && spec_node["provider"].is_string() {
        let mut selected =
            json!({ "provider": spec_node["provider"], "model": spec_node["model"] });
        for key in ["instanceId", "options"] {
            if let Some(value) = spec_node.get(key) {
                selected[key] = value.clone();
            }
        }
        return selected;
    }
    run["modelSelection"].clone()
}

/// How long a `wait` step sleeps before trying again (TypeScript `QUOTA_WAIT_MS`).
const FLOW_QUOTA_WAIT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// TypeScript `isQuotaError`: the provider's last error says it ran out of quota.
fn is_quota_error(text: Option<&str>) -> bool {
    static QUOTA_ERROR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)rate[ _-]?limit|usage limit|quota|too many requests|\b429\b|insufficient_quota|credit balance|limit reached|resets? (at|in)",
        )
        .expect("quota regex")
    });
    text.is_some_and(|text| QUOTA_ERROR.is_match(text))
}

/// TypeScript `dataTermsRank`: a provider's data terms, worst (`standard`) first.
fn flow_data_terms_rank(spec: &Value, provider: &str) -> u8 {
    match spec["dataTerms"][provider].as_str() {
        Some("zero_retention") => 2,
        Some("no_training") => 1,
        _ => 0,
    }
}

/// TypeScript `nextAllowedProvider`: the next allowed provider whose data terms are at least
/// as good as `current`'s.
fn flow_next_allowed_provider(spec: &Value, current: &str, skip: &[String]) -> Option<String> {
    let floor = flow_data_terms_rank(spec, current);
    spec["allowedProviders"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find(|provider| {
            *provider != current
                && !skip.iter().any(|s| s == provider)
                && flow_data_terms_rank(spec, provider) >= floor
        })
        .map(str::to_string)
}

#[derive(Debug, PartialEq, Eq)]
enum QuotaDecision {
    Switch { provider: String },
    Ask { reason: String },
    Wait { reason: String },
}

/// TypeScript `decideQuota`: autopilot switches on its own, every other mode asks first.
fn decide_flow_quota(
    spec: &Value,
    node: &Value,
    current: &str,
    exhausted: &[String],
) -> QuotaDecision {
    let policy =
        node["onQuota"]
            .as_str()
            .unwrap_or(if node["mode"].as_str() == Some("autopilot") {
                "switch"
            } else {
                "ask"
            });
    if policy == "ask" {
        return QuotaDecision::Ask {
            reason: format!("{current} ran out of quota. Switch provider or wait for the reset."),
        };
    }
    if policy == "switch" {
        if let Some(provider) = flow_next_allowed_provider(spec, current, exhausted) {
            return QuotaDecision::Switch { provider };
        }
    }
    QuotaDecision::Wait {
        reason: format!(
            "{current} ran out of quota{}; trying again in {} min.",
            if policy == "switch" {
                " and no allowed provider with the same data terms is left"
            } else {
                ""
            },
            FLOW_QUOTA_WAIT.as_secs() / 60
        ),
    }
}

/// TypeScript `automationCadenceLabel`.
pub(crate) fn automation_cadence_label(schedule: &Value) -> String {
    let text = |key: &str| schedule[key].as_str().unwrap_or_default().to_string();
    match schedule["type"].as_str().unwrap_or_default() {
        "manual" => "Manual".into(),
        "project-event" => "On project events".into(),
        "once" => format!("Once {}", text("runAt")),
        "interval" => {
            let seconds = schedule["everySeconds"].as_i64().unwrap_or_default();
            if seconds % 60 == 0 {
                format!("Every {}m", seconds / 60)
            } else {
                format!("Every {seconds}s")
            }
        }
        "daily" => format!("Daily at {}", text("timeOfDay")),
        "weekdays" => format!("Weekdays at {}", text("timeOfDay")),
        "weekly" => format!(
            "Weekly on day {} at {}",
            schedule["dayOfWeek"].as_i64().unwrap_or_default(),
            text("timeOfDay")
        ),
        "cron" => format!("Cron {}", text("expression")),
        other => other.to_string(),
    }
}

/// TypeScript `buildAutomationProposalActivity`: the transcript row for a suggested automation.
pub(crate) fn automation_proposal_activity(definition: &Value, proposal_state: &str) -> Value {
    let label = match proposal_state {
        "pending" => "Suggested",
        "accepted" => "Accepted",
        _ => "Dismissed",
    };
    let automation_id = definition["id"].as_str().unwrap_or_default();
    json!({
        "id": format!("automation-proposal:{automation_id}"),
        "tone": "info",
        "kind": "automation.created",
        "summary": format!("{label} automation: {}", definition["name"].as_str().unwrap_or_default()),
        "payload": {
            "source": "agent-gateway",
            "automationId": automation_id,
            "automationName": definition["name"],
            "mode": definition["mode"],
            "cadenceLabel": automation_cadence_label(&definition["schedule"]),
            "proposalState": proposal_state,
        },
        "turnId": Value::Null,
        "createdAt": definition["createdAt"],
    })
}

/// TypeScript `publishProposalActivity`: rewrites the proposal row in the thread that suggested
/// it. A failure is logged; the resolution already happened.
async fn publish_proposal_activity(
    state: &Arc<AppState>,
    definition: &Value,
    proposal_state: &str,
) {
    let Some(thread_id) = definition["sourceThreadId"].as_str() else {
        return;
    };
    let automation_id = definition["id"].as_str().unwrap_or_default();
    let command = json!({
        "type": "thread.activity.append",
        "commandId": format!("automation:{automation_id}:proposal:{}", Uuid::new_v4()),
        "threadId": thread_id,
        "activity": automation_proposal_activity(definition, proposal_state),
        "createdAt": now_iso(),
    });
    if let Err(err) = super::orchestration::dispatch_command(state.clone(), command).await {
        tracing::warn!(automation_id, proposal_state, error = %err.message, "automation proposal activity could not be updated");
    }
}

/// Validates `schedule` and returns the seconds between its first two runs from now, or `None`
/// when it does not repeat (TypeScript `computeAutomationScheduleSpacingSeconds`).
pub(crate) fn automation_schedule_spacing_seconds(
    state: &AppState,
    schedule: &Value,
) -> Result<Option<f64>, RpcError> {
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("DB unavailable"))?;
    let db = db
        .lock()
        .map_err(|_| RpcError::new("Database lock poisoned"))?;
    let now = now_iso();
    let id = "schedule-spacing";
    let first = super::schedule::next(&db, id, schedule, &now, &now)?;
    if matches!(
        schedule["type"].as_str(),
        Some("manual" | "once" | "project-event")
    ) {
        return Ok(None);
    }
    let Some(first) = first else {
        return Ok(None);
    };
    let Some(second) = super::schedule::next(&db, id, schedule, &first, &first)? else {
        return Ok(None);
    };
    let millis = |iso: &str| {
        chrono::DateTime::parse_from_rfc3339(iso)
            .map(|t| t.timestamp_millis())
            .ok()
    };
    Ok(match (millis(&first), millis(&second)) {
        (Some(a), Some(b)) if b > a => Some((b - a) as f64 / 1000.0),
        _ => None,
    })
}

/// TypeScript `DEFAULT_MODEL_BY_PROVIDER`, used only when the provider's live catalog is unknown.
pub(crate) fn flow_fallback_model(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "codex" => "gpt-6-astra",
        "claudeAgent" => "claude-opus-5-5",
        "cursor" => "auto",
        "devin" => "adaptive",
        "antigravity" => "Gemini 3.5 Flash",
        "grok" => "grok-4.6",
        "droid" => "claude-opus-4-8",
        "opencode" => "openai/gpt-5",
        "pi" => "openai/gpt-5.5",
        _ => return None,
    })
}

/// Model for a step that failover moved to `provider` (TypeScript
/// `decodeFailoverModelSelection`). Prefers the model the provider itself reported as its first
/// model when Saint has probed it, then the shared default; effort is left to the provider
/// (`auto`) where the provider takes one.
fn flow_failover_model_selection(state: &AppState, provider: &str) -> Result<Value, RpcError> {
    let probed = state
        .provider_statuses_cache
        .read()
        .ok()
        .and_then(|guard| guard.as_ref().map(|(_, statuses)| statuses.clone()))
        .and_then(|statuses| {
            statuses.as_array()?.iter().find_map(|status| {
                (status["instanceId"].as_str() == Some(provider))
                    .then(|| status["models"][0]["slug"].as_str().map(str::to_string))
                    .flatten()
            })
        });
    let model = probed
        .or_else(|| flow_fallback_model(provider).map(str::to_string))
        .filter(|model| !model.is_empty())
        .ok_or_else(|| RpcError::new(format!("Unknown provider \"{provider}\".")))?;
    let mut selection = json!({ "provider": provider, "instanceId": provider, "model": model });
    if let Ok(kind) = serde_json::from_value::<saint_contracts::ProviderKind>(json!(provider)) {
        if kind != saint_contracts::ProviderKind::Opencode {
            let key = saint_contracts::get_primary_effort_option_key(kind);
            selection["options"] = json!({ key: "auto" });
        }
    }
    Ok(selection)
}

fn flow_provider_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn push_unique(list: &mut Vec<String>, item: &str) {
    if !list.iter().any(|entry| entry == item) {
        list.push(item.to_string());
    }
}

/// Continues a step in the background, after the caller releases `FLOW_MUTATIONS`.
fn spawn_flow_continue(state: &Arc<AppState>, flow_id: &str, node_id: &str, reason: String) {
    let (state, flow_id, node_id) = (state.clone(), flow_id.to_string(), node_id.to_string());
    tokio::spawn(async move {
        let _guard = FLOW_MUTATIONS.lock().await;
        if let Err(err) = continue_flow_node(&state, &flow_id, &node_id, &reason).await {
            tracing::warn!(error = %err.message, %flow_id, %node_id, "flow failover could not continue the step");
        }
    });
}

/// A step's provider ran out of quota: switch, ask or wait per its `onQuota` (TypeScript
/// `applyQuota`). Callers hold `FLOW_MUTATIONS`.
fn apply_flow_quota(
    state: &Arc<AppState>,
    fs: &FlowState,
    node: &Value,
    spec_node: &Value,
    turn_id: &str,
) -> Result<(), RpcError> {
    let flow_id = fs.run["id"].as_str().unwrap_or_default();
    let node_id = node["nodeId"].as_str().unwrap_or_default();
    let current = flow_node_model_selection(&fs.run, spec_node, node)["provider"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let mut exhausted = flow_provider_list(&node["quotaExhausted"]);
    push_unique(&mut exhausted, &current);
    match decide_flow_quota(&fs.run["spec"], spec_node, &current, &exhausted) {
        QuotaDecision::Switch { provider } => {
            let model_override = flow_failover_model_selection(state, &provider)?;
            save_flow_node(
                state,
                node,
                json!({
                    "lastTurnId": turn_id,
                    "quotaExhausted": exhausted,
                    "modelOverride": model_override,
                }),
            )?;
            record_ledger(
                state,
                "node.quota_switch",
                FLOW_ACTOR,
                Some(flow_id),
                Some(node_id),
                json!({ "from": current, "to": provider }),
            );
            spawn_flow_continue(
                state,
                flow_id,
                node_id,
                format!("{current} ran out of quota; continuing on {provider}"),
            );
        }
        decision @ (QuotaDecision::Ask { .. } | QuotaDecision::Wait { .. }) => {
            let (kind, reason, retry_at) = match decision {
                QuotaDecision::Wait { reason } => {
                    let at = chrono::Utc::now()
                        + chrono::Duration::from_std(FLOW_QUOTA_WAIT).unwrap_or_default();
                    let at = at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                    ("node.quota_wait", reason, Value::String(at))
                }
                QuotaDecision::Ask { reason } => ("node.quota_ask", reason, Value::Null),
                QuotaDecision::Switch { .. } => unreachable!(),
            };
            save_flow_node(
                state,
                node,
                json!({
                    "lastTurnId": turn_id,
                    "quotaExhausted": exhausted,
                    "status": "needs_you",
                    "statusReason": reason,
                    "quotaRetryAt": retry_at,
                }),
            )?;
            record_ledger(
                state,
                kind,
                FLOW_ACTOR,
                Some(flow_id),
                Some(node_id),
                json!({ "provider": current }),
            );
            if !retry_at.is_null() {
                // The retry time is saved on the step; the minute clock also picks it up after
                // a restart.
                let (state, flow_id, node_id) =
                    (state.clone(), flow_id.to_string(), node_id.to_string());
                tokio::spawn(async move {
                    tokio::time::sleep(FLOW_QUOTA_WAIT).await;
                    retry_flow_quota_wait(&state, &flow_id, &node_id).await;
                });
            }
        }
    }
    Ok(())
}

/// Retries a step whose quota wait is over, once: the saved retry time is cleared first
/// (TypeScript `retryQuotaWait`).
async fn retry_flow_quota_wait(state: &Arc<AppState>, flow_id: &str, node_id: &str) {
    let _guard = FLOW_MUTATIONS.lock().await;
    let Ok(fs) = load_flow(state, flow_id) else {
        return;
    };
    let Some(node) = fs.node(node_id).cloned() else {
        return;
    };
    if node["quotaRetryAt"].is_null() || node["status"].as_str() != Some("needs_you") {
        return;
    }
    if save_flow_node(state, &node, json!({ "quotaRetryAt": null })).is_err() {
        return;
    }
    if let Err(err) =
        continue_flow_node(state, flow_id, node_id, "retrying after a quota wait").await
    {
        tracing::warn!(error = %err.message, %flow_id, %node_id, "flow quota retry failed");
    }
}

/// Once a minute, ticks every running flow (wall-clock budgets, held steps) and retries steps
/// whose quota wait is over (TypeScript `FlowService` minute clock).
fn spawn_flow_clock(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            interval.tick().await;
            let runs = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_flow_runs_json().ok())
                .unwrap_or_default();
            let now = now_iso();
            for run in runs
                .iter()
                .filter(|r| r["status"].as_str() == Some("running"))
            {
                let Some(flow_id) = run["id"].as_str() else {
                    continue;
                };
                let due: Vec<String> = {
                    let _guard = FLOW_MUTATIONS.lock().await;
                    if let Err(err) = tick_flow(&state, flow_id).await {
                        tracing::warn!(error = %err.message, %flow_id, "flow budget check failed");
                    }
                    load_flow(&state, flow_id)
                        .map(|fs| {
                            fs.nodes
                                .iter()
                                .filter(|node| {
                                    node["status"].as_str() == Some("needs_you")
                                        && node["quotaRetryAt"]
                                            .as_str()
                                            .is_some_and(|at| at <= now.as_str())
                                })
                                .filter_map(|node| node["nodeId"].as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default()
                };
                for node_id in due {
                    retry_flow_quota_wait(&state, flow_id, &node_id).await;
                }
            }
        }
    });
}

/// TypeScript `saveSpec` slug: runs of anything but `a-z0-9` become one dash, at most 64
/// characters, `flow` when nothing is left.
fn flow_spec_slug(name: &str) -> String {
    let mut slug = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug: String = slug.trim_matches('-').chars().take(64).collect();
    if slug.is_empty() {
        "flow".to_string()
    } else {
        slug
    }
}

/// Turns an automation on or off the way `automation.update` does: the next run is
/// recomputed (cleared while off) and `definition-upserted` is published. `None` when the
/// automation no longer exists.
pub(crate) fn set_automation_enabled(
    state: &AppState,
    db: &saint_sqlite::SqliteStore,
    id: &str,
    enabled: bool,
) -> Result<Option<Value>, RpcError> {
    let Some(current) = db
        .get_automation_json(id)
        .map_err(|e| RpcError::new(e.to_string()))?
    else {
        return Ok(None);
    };
    let now = now_iso();
    let next = super::schedule::next(db, id, &current["schedule"], &now, &now)?;
    let update = AutomationUpdateParams {
        enabled: Some(enabled),
        next_run_at: Some(next.filter(|_| enabled)),
        ..AutomationUpdateParams::default()
    };
    let updated = db
        .update_automation_full(id, &update)
        .map_err(|e| RpcError::new(e.to_string()))?;
    if let Some(definition) = &updated {
        let _ = state
            .events
            .automations
            .send(json!({ "type": "definition-upserted", "definition": definition }));
    }
    Ok(updated)
}

fn with_extra(extra: &Value, fields: Value) -> Value {
    let mut merged = extra.clone();
    if let (Some(obj), Value::Object(fields)) = (merged.as_object_mut(), fields) {
        obj.extend(fields);
    }
    merged
}

/// Carries out a node decision (TypeScript `applyNodeDecision`). Callers hold
/// `FLOW_MUTATIONS` and tick afterwards.
async fn apply_flow_node_decision(
    state: &Arc<AppState>,
    flow_id: &str,
    node_id: &str,
    decision: NodeDecision,
    extra: Value,
) -> Result<(), RpcError> {
    let fs = load_flow(state, flow_id)?;
    let node = fs.require_node(node_id)?.clone();
    let failures = fs.run["consecutiveFailures"].as_u64().unwrap_or(0);
    match decision {
        NodeDecision::Settle => {
            save_flow_node(
                state,
                &node,
                with_extra(&extra, json!({ "status": "settled", "statusReason": null })),
            )?;
            save_flow_run(state, &fs.run, json!({ "consecutiveFailures": 0 }))?;
            record_ledger(
                state,
                "node.settled",
                FLOW_ACTOR,
                Some(flow_id),
                Some(node_id),
                Value::Null,
            );
        }
        NodeDecision::Refix { failure } => {
            let attempt = node["attempts"].as_u64().unwrap_or(0) + 1;
            let refix_number =
                (attempt - 1).saturating_sub(node["refixBase"].as_u64().unwrap_or(0));
            let spec_node = fs.spec_node(node_id);
            save_flow_node(
                state,
                &node,
                with_extra(
                    &extra,
                    json!({
                        "status": "running",
                        "attempts": attempt,
                        "statusReason": format!("Refix {refix_number}."),
                    }),
                ),
            )?;
            save_flow_run(
                state,
                &fs.run,
                json!({ "consecutiveFailures": failures + 1 }),
            )?;
            let command_key = format!("flow:{flow_id}:{node_id}:{attempt}:refix");
            let turn = json!({
                "type": "thread.turn.start",
                "commandId": format!("{command_key}:turn-start"),
                "threadId": node["threadId"],
                "message": {
                    "messageId": format!("{command_key}:message"),
                    "role": "user",
                    "text": render_flow_refix_message(
                        refix_number,
                        spec_node["maxRefix"].as_u64().unwrap_or(FLOW_DEFAULT_MAX_REFIX),
                        &failure,
                    ),
                    "attachments": [],
                },
                "modelSelection": flow_node_model_selection(&fs.run, &spec_node, &node),
                "dispatchMode": "queue",
                "runtimeMode": fs.run["runtimeMode"],
                "interactionMode": "default",
                "createdAt": now_iso(),
            });
            crate::rpc::orchestration::dispatch_command(state.clone(), turn)
                .await
                .map_err(|e| {
                    RpcError::new(format!(
                        "Could not send the refix to \"{node_id}\". {}",
                        e.message
                    ))
                })?;
            record_ledger(
                state,
                "node.refix",
                FLOW_ACTOR,
                Some(flow_id),
                Some(node_id),
                json!({ "attempt": attempt }),
            );
        }
        NodeDecision::NeedsYou {
            reason,
            counts_as_failure,
        } => {
            // Autopilot out of refixes: another agent gets the step before a person is asked.
            let spec_node = fs.spec_node(node_id);
            if counts_as_failure && spec_node["mode"].as_str() == Some("autopilot") {
                let current = flow_node_model_selection(&fs.run, &spec_node, &node)["provider"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let mut tried = flow_provider_list(&node["refixExhausted"]);
                push_unique(&mut tried, &current);
                let mut skip = tried.clone();
                skip.extend(flow_provider_list(&node["quotaExhausted"]));
                if let Some(next) = flow_next_allowed_provider(&fs.run["spec"], &current, &skip) {
                    let model_override = flow_failover_model_selection(state, &next)?;
                    // Back to running: a gating step cannot be continued, and a later gate pass
                    // would find it still gating and hand it to the person anyway.
                    save_flow_node(
                        state,
                        &node,
                        with_extra(
                            &extra,
                            json!({
                                "status": "running",
                                "refixExhausted": tried,
                                "modelOverride": model_override,
                                "freshRefixes": true,
                                "statusReason": format!(
                                    "Refixes used up on {current}; continuing on {next}."
                                ),
                            }),
                        ),
                    )?;
                    record_ledger(
                        state,
                        "node.autopilot_switch",
                        FLOW_ACTOR,
                        Some(flow_id),
                        Some(node_id),
                        json!({ "from": current, "to": next }),
                    );
                    spawn_flow_continue(
                        state,
                        flow_id,
                        node_id,
                        format!("{current} used up its refixes; continuing on {next}"),
                    );
                    return Ok(());
                }
            }
            save_flow_node(
                state,
                &node,
                with_extra(
                    &extra,
                    json!({ "status": "needs_you", "statusReason": reason }),
                ),
            )?;
            let next = failures + u64::from(counts_as_failure);
            save_flow_run(state, &fs.run, json!({ "consecutiveFailures": next }))?;
            record_ledger(
                state,
                "node.needs_you",
                FLOW_ACTOR,
                Some(flow_id),
                Some(node_id),
                json!({ "reason": reason }),
            );
        }
        NodeDecision::Fail { reason } => {
            save_flow_node(
                state,
                &node,
                with_extra(
                    &extra,
                    json!({ "status": "failed", "statusReason": reason }),
                ),
            )?;
            save_flow_run(
                state,
                &fs.run,
                json!({ "consecutiveFailures": failures + 1 }),
            )?;
            record_ledger(
                state,
                "node.failed",
                FLOW_ACTOR,
                Some(flow_id),
                Some(node_id),
                json!({ "reason": reason }),
            );
        }
    }
    Ok(())
}

/// Claims a ready node, creates its thread, and starts its turn (TypeScript `spawnNode`).
/// A launch failure hands the node to the person instead of leaving it running.
async fn spawn_flow_node(
    state: &Arc<AppState>,
    flow_id: &str,
    node_id: &str,
    continuation: Option<&str>,
) -> Result<(), RpcError> {
    let fs = load_flow(state, flow_id)?;
    let node = fs.require_node(node_id)?.clone();
    let spec_node = fs.spec_node(node_id);
    let attempt = node["attempts"].as_u64().unwrap_or(0) + 1;
    let thread_id = flow_node_thread_id(flow_id, node_id, attempt);
    let command_key = format!("flow:{flow_id}:{node_id}:{attempt}");
    let model_selection = flow_node_model_selection(&fs.run, &spec_node, &node);
    let step_cwd = flow_gate::ensure_flow_cwd(state, &fs.run).await;
    let own_worktree = step_cwd
        .as_ref()
        .and_then(|(path, own)| own.then(|| path.clone()));
    // A gated step remembers the working tree it started from, so protected-path edits count
    // from here.
    let gate_cwd = spec_node["gate"]
        .is_object()
        .then(|| step_cwd.map(|(path, _)| path))
        .flatten();
    let baseline_ref = match gate_cwd {
        Some(cwd) => flow_gate::capture_gate_baseline(&cwd).await,
        None => None,
    };
    let refix_base = if node["freshRefixes"].as_bool() == Some(true) {
        attempt - 1
    } else {
        node["refixBase"].as_u64().unwrap_or(0) + u64::from(continuation.is_some())
    };
    save_flow_node(
        state,
        &node,
        json!({
            "status": "running",
            "threadId": thread_id,
            "attempts": attempt,
            "refixBase": refix_base,
            "freshRefixes": false,
            "statusReason": null,
            "baselineRef": baseline_ref,
            "lastTurnId": null,
        }),
    )?;
    let incoming: Vec<(String, Value)> = fs.run["spec"]["edges"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["to"].as_str() == Some(node_id))
        .filter_map(|e| e["from"].as_str())
        .map(|from| {
            let handoff = fs.node(from).map_or(Value::Null, |n| n["handoff"].clone());
            (from.to_string(), handoff)
        })
        .collect();
    let now = now_iso();
    let launched: Result<(), RpcError> = async {
        validate_effort_value(&model_selection, &format!("Node \"{node_id}\""))?;
        crate::rpc::orchestration::dispatch_command(
            state.clone(),
            json!({
                "type": "thread.create",
                "commandId": format!("{command_key}:thread-create"),
                "threadId": thread_id,
                "projectId": fs.run["projectId"],
                "title": format!(
                    "{} · {}",
                    fs.run["spec"]["name"].as_str().unwrap_or("Flow"),
                    spec_node["role"].as_str().unwrap_or("Agent")
                ),
                "creationSource": "flow_node",
                "modelSelection": model_selection,
                "runtimeMode": fs.run["runtimeMode"],
                "interactionMode": "default",
                "envMode": if own_worktree.is_some() { "worktree" } else { "local" },
                "branch": own_worktree.as_ref().map(|_| format!("saint/flow-{flow_id}")),
                "worktreePath": own_worktree.as_ref().map(|path| path.to_string_lossy().into_owned()),
                "createdAt": now,
            }),
        )
        .await
        .map_err(|e| {
            RpcError::new(format!(
                "Could not create the thread for \"{node_id}\". {}",
                e.message
            ))
        })?;
        crate::rpc::orchestration::dispatch_command(
            state.clone(),
            json!({
                "type": "thread.turn.start",
                "commandId": format!("{command_key}:turn-start"),
                "threadId": thread_id,
                "message": {
                    "messageId": format!("{command_key}:message"),
                    "role": "user",
                    "text": render_flow_node_prompt(&fs.run, &spec_node, &incoming, continuation),
                    "attachments": [],
                },
                "modelSelection": model_selection,
                "dispatchMode": "queue",
                "runtimeMode": fs.run["runtimeMode"],
                "interactionMode": "default",
                "createdAt": now,
            }),
        )
        .await
        .map_err(|e| RpcError::new(format!("Could not start \"{node_id}\". {}", e.message)))?;
        Ok(())
    }
    .await;
    if let Err(err) = launched {
        return apply_flow_node_decision(
            state,
            flow_id,
            node_id,
            NodeDecision::NeedsYou {
                reason: err.message.trim().to_string(),
                counts_as_failure: true,
            },
            json!({}),
        )
        .await;
    }
    record_ledger(
        state,
        "node.started",
        FLOW_ACTOR,
        Some(flow_id),
        Some(node_id),
        json!({ "attempt": attempt, "threadId": thread_id }),
    );
    // Mail sent to the step before its thread existed goes out now, queued behind its first
    // prompt (TypeScript `onNodeStarted` → `SapBus.deliver`).
    if let Err(err) = crate::sap_bus::deliver(state, flow_id, node_id).await {
        tracing::warn!(error = %err, %flow_id, %node_id, "could not deliver waiting SAP messages");
    }
    let (watch_state, watch_flow, watch_node) =
        (state.clone(), flow_id.to_string(), node_id.to_string());
    tokio::spawn(async move {
        watch_flow_node(watch_state, watch_flow, watch_node, thread_id).await;
    });
    Ok(())
}

/// Interrupts every running step's turn (TypeScript `stopRunningNodes`) and kills the process
/// tree of every gate still running.
async fn stop_running_flow_nodes(
    state: &Arc<AppState>,
    flow_id: &str,
    nodes: &[Value],
    label: &str,
) {
    for node in nodes {
        let Some(thread_id) = node["threadId"].as_str() else {
            continue;
        };
        if !matches!(node["status"].as_str(), Some("running" | "gating")) {
            continue;
        }
        if node["status"].as_str() == Some("gating") {
            flow_gate::cancel_gate(flow_id, node["nodeId"].as_str().unwrap_or_default());
        }
        let command = json!({
            "type": "thread.turn.interrupt",
            "commandId": format!(
                "flow:{flow_id}:{}:{}:{label}",
                node["nodeId"].as_str().unwrap_or_default(),
                node["attempts"].as_u64().unwrap_or(0)
            ),
            "threadId": thread_id,
            "requestedBy": "system",
            "createdAt": now_iso(),
        });
        let _ = crate::rpc::orchestration::dispatch_command(state.clone(), command).await;
    }
}

/// Applies scheduler decisions until nothing changes (TypeScript `tick`). Callers hold
/// `FLOW_MUTATIONS`.
async fn tick_flow(state: &Arc<AppState>, flow_id: &str) -> Result<(), RpcError> {
    if let Err(err) = refresh_flow_usage(state, flow_id) {
        tracing::warn!(error = %err.message, %flow_id, "flow usage refresh failed");
    }
    // Sample once per tick, only when a step can launch. Recheck seats
    // between steps because the preceding dispatch may have used the last one.
    let mut memory = None;
    loop {
        let fs = load_flow(state, flow_id)?;
        let mut changed = false;
        for step in decide_flow(&fs.run, &fs.nodes, &fs.approved_edges) {
            match step {
                FlowStep::Promote(node_id) => {
                    if let Some(node) = load_flow(state, flow_id)?.node(&node_id) {
                        save_flow_node(state, node, json!({ "status": "ready" }))?;
                        changed = true;
                    }
                }
                FlowStep::Spawn(node_id) => {
                    let fresh = load_flow(state, flow_id)?;
                    let Some(node) = fresh.node(&node_id).filter(|n| n["status"] == "ready") else {
                        continue;
                    };
                    let sample = match memory {
                        Some(value) => value,
                        None => {
                            let value =
                                super::server_and_provider::host_memory_sample(state).await?;
                            memory = Some(value);
                            value
                        }
                    };
                    if let Some(wait) =
                        super::server_and_provider::flow_admission(state, sample).await?
                    {
                        if node["statusReason"] != wait {
                            save_flow_node(state, node, json!({"statusReason":wait}))?;
                        }
                        continue;
                    }
                    spawn_flow_node(state, flow_id, &node_id, None).await?;
                    changed = true;
                }
                FlowStep::AwaitEdge { from, to } => {
                    let fresh = load_flow(state, flow_id)?;
                    let Some(node) = fresh.node(&to) else {
                        continue;
                    };
                    if node["status"].as_str() == Some("blocked") {
                        continue;
                    }
                    save_flow_node(
                        state,
                        node,
                        json!({
                            "status": "blocked",
                            "statusReason": format!("Waiting for approval of {from}->{to}."),
                        }),
                    )?;
                    record_ledger(
                        state,
                        "edge.awaiting",
                        FLOW_ACTOR,
                        Some(flow_id),
                        Some(&to),
                        json!({ "type": "await_edge", "from": from, "to": to }),
                    );
                }
                FlowStep::Complete => {
                    save_flow_run(
                        state,
                        &fs.run,
                        json!({ "status": "completed", "statusReason": null }),
                    )?;
                    record_ledger(
                        state,
                        "flow.completed",
                        FLOW_ACTOR,
                        Some(flow_id),
                        None,
                        Value::Null,
                    );
                }
                FlowStep::Fail(reason) => {
                    save_flow_run(
                        state,
                        &fs.run,
                        json!({ "status": "failed", "statusReason": reason }),
                    )?;
                    record_ledger(
                        state,
                        "flow.failed",
                        FLOW_ACTOR,
                        Some(flow_id),
                        None,
                        json!({ "reason": reason }),
                    );
                    stop_running_flow_nodes(state, flow_id, &fs.nodes, "failed").await;
                }
            }
        }
        if !changed {
            return Ok(());
        }
    }
}

/// Acts on the node thread's latest settled turn once (TypeScript `reconcileThread`).
/// Returns whether the node still waits on a turn of this thread.
async fn reconcile_flow_node(
    state: &Arc<AppState>,
    flow_id: &str,
    node_id: &str,
    thread_id: &str,
) -> Result<bool, RpcError> {
    let _guard = FLOW_MUTATIONS.lock().await;
    let fs = load_flow(state, flow_id)?;
    let Some(node) = fs.node(node_id).cloned() else {
        return Ok(false);
    };
    if node["status"].as_str() != Some("running") || node["threadId"].as_str() != Some(thread_id) {
        return Ok(false);
    }
    // A cancelled or finished flow still records how its last turns ended, as TypeScript
    // `reconcileThread` does, but never starts more work: no gate and no refix.
    let run_ended = matches!(
        fs.run["status"].as_str(),
        Some("completed" | "failed" | "cancelled")
    );
    let turn = flow_db(state)?
        .get_latest_turn_json(thread_id)
        .map_err(|e| RpcError::new(e.to_string()))?;
    let Some(turn) = turn else {
        return Ok(true);
    };
    let turn_id = turn["turnId"].as_str().unwrap_or_default().to_string();
    let turn_state = turn["state"].as_str().unwrap_or("running");
    if turn_state == "running" || node["lastTurnId"].as_str() == Some(turn_id.as_str()) {
        return Ok(true);
    }
    let spec_node = fs.spec_node(node_id);
    if run_ended {
        // Keep the node recoverable if persisting usage fails.
        refresh_flow_usage(state, flow_id)?;
        let decision = match turn_state {
            "completed" if !spec_node["gate"].is_object() => NodeDecision::Settle,
            "completed" => NodeDecision::Fail {
                reason: "The flow ended before the gate ran.".to_string(),
            },
            "interrupted" => NodeDecision::Fail {
                reason: "The turn was interrupted.".to_string(),
            },
            _ => NodeDecision::Fail {
                reason: "The turn failed.".to_string(),
            },
        };
        apply_flow_node_decision(
            state,
            flow_id,
            node_id,
            decision,
            json!({ "lastTurnId": turn_id }),
        )
        .await?;
        return Ok(false);
    }
    if turn_state != "completed" {
        let last_error = flow_db(state)?
            .get_thread_session_json(thread_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .and_then(|session| session["lastError"].as_str().map(str::to_string));
        if is_quota_error(last_error.as_deref()) {
            apply_flow_quota(state, &fs, &node, &spec_node, &turn_id)?;
            return Ok(false);
        }
    }
    if turn_state == "completed" && spec_node["gate"].is_object() {
        // The step says it is done: Saint runs its gate itself before trusting that.
        save_flow_node(
            state,
            &node,
            json!({ "status": "gating", "lastTurnId": turn_id }),
        )?;
        record_ledger(
            state,
            "gate.started",
            FLOW_ACTOR,
            Some(flow_id),
            Some(node_id),
            Value::Null,
        );
        flow_gate::spawn_gate(state, flow_id, node_id);
        return Ok(false);
    }
    let outcome = match turn_state {
        "completed" => Ok(()),
        "interrupted" => Err("The turn was interrupted.".to_string()),
        _ => Err("The turn failed.".to_string()),
    };
    let decision = decide_node_after_turn(
        spec_node["mode"].as_str(),
        node["attempts"]
            .as_u64()
            .unwrap_or(0)
            .saturating_sub(node["refixBase"].as_u64().unwrap_or(0)),
        spec_node["maxRefix"].as_u64(),
        outcome,
    );
    let refixing = matches!(decision, NodeDecision::Refix { .. });
    apply_flow_node_decision(
        state,
        flow_id,
        node_id,
        decision,
        json!({ "lastTurnId": turn_id }),
    )
    .await?;
    tick_flow(state, flow_id).await?;
    Ok(refixing)
}

/// Follows one node thread until its turn settles and the node leaves `running`.
/// Boxed with an explicit `Send` bound: watching re-enters the scheduler, which spawns
/// watchers, and the explicit type breaks that cycle for the compiler.
fn watch_flow_node(
    state: Arc<AppState>,
    flow_id: String,
    node_id: String,
    thread_id: String,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async move {
        let mut polls: u32 = 0;
        loop {
            tokio::time::sleep(FLOW_WATCH_INTERVAL).await;
            polls = polls.wrapping_add(1);
            // Spend is checked every few seconds while the turn runs, so a token, tool-call or
            // sub-agent budget stops the flow mid-turn (TypeScript flushes usage every 3s).
            if polls % FLOW_USAGE_POLLS == 0 {
                let _guard = FLOW_MUTATIONS.lock().await;
                if matches!(refresh_flow_usage(&state, &flow_id), Ok(true)) {
                    if let Err(err) = tick_flow(&state, &flow_id).await {
                        tracing::warn!(error = %err.message, %flow_id, "flow budget check failed");
                    }
                }
            }
            match reconcile_flow_node(&state, &flow_id, &node_id, &thread_id).await {
                Ok(true) => {}
                Ok(false) => return,
                Err(err) => {
                    tracing::warn!(error = %err.message, %flow_id, %node_id, "flow reactor failed to reconcile thread");
                    return;
                }
            }
        }
    })
}

// A shutdown can interrupt the final watcher poll after cancellation.
async fn recover_ended_flow_nodes(state: &Arc<AppState>) -> Result<(), RpcError> {
    let nodes = flow_db(state)?
        .ended_flow_running_nodes()
        .map_err(|e| RpcError::new(e.to_string()))?;
    for (flow_id, node_id, thread_id) in nodes {
        if let Err(error) = reconcile_flow_node(state, &flow_id, &node_id, &thread_id).await {
            tracing::warn!(?error, %flow_id, %node_id, "Failed to recover ended flow node");
        }
    }
    Ok(())
}

/// Resumes watching node threads of running flows after a restart (TypeScript `recover`).
pub fn spawn_flow_recovery(state: Arc<AppState>) {
    tokio::spawn(async move {
        if let Err(error) = recover_ended_flow_nodes(&state).await {
            tracing::warn!(?error, "Failed to find pending nodes of ended flows");
        }
        let runs = state
            .db
            .as_ref()
            .and_then(|db| db.lock().ok()?.list_flow_runs_json().ok())
            .unwrap_or_default();
        for run in runs
            .iter()
            .filter(|r| r["status"].as_str() == Some("running"))
        {
            let Some(flow_id) = run["id"].as_str() else {
                continue;
            };
            let Ok(fs) = load_flow(&state, flow_id) else {
                continue;
            };
            for node in &fs.nodes {
                // A gate interrupted by a restart runs again.
                if let (Some("gating"), Some(node_id)) =
                    (node["status"].as_str(), node["nodeId"].as_str())
                {
                    flow_gate::spawn_gate(&state, flow_id, node_id);
                    continue;
                }
                if let (Some("running"), Some(thread_id), Some(node_id)) = (
                    node["status"].as_str(),
                    node["threadId"].as_str(),
                    node["nodeId"].as_str(),
                ) {
                    let (s, f, n, t) = (
                        state.clone(),
                        flow_id.to_string(),
                        node_id.to_string(),
                        thread_id.to_string(),
                    );
                    tokio::spawn(async move { watch_flow_node(s, f, n, t).await });
                }
            }
            let _guard = FLOW_MUTATIONS.lock().await;
            if let Err(err) = tick_flow(&state, flow_id).await {
                tracing::warn!(error = %err.message, %flow_id, "flow recovery tick failed");
            }
        }
    });
}

/// pause / resume / cancel (TypeScript `setRunStatus`). Returns the state before the change,
/// or `None` when the flow already had that status.
async fn set_flow_run_status(
    state: &Arc<AppState>,
    flow_id: &str,
    status: &str,
    kind: &str,
) -> Result<Option<FlowState>, RpcError> {
    let fs = load_flow(state, flow_id)?;
    let current = fs.run["status"].as_str().unwrap_or_default().to_string();
    if current == status {
        return Ok(None);
    }
    if current != "running" && current != "paused" {
        return Err(RpcError::new(format!("The flow is already {current}.")));
    }
    save_flow_run(
        state,
        &fs.run,
        json!({ "status": status, "statusReason": null }),
    )?;
    record_ledger(state, kind, FLOW_USER, Some(flow_id), None, Value::Null);
    if status == "running" {
        tick_flow(state, flow_id).await?;
    }
    Ok(Some(fs))
}

/// Moves a running or waiting step into a clean session that starts from a snapshot of its
/// thread (TypeScript `continueNode`). Callers hold `FLOW_MUTATIONS`.
async fn continue_flow_node(
    state: &Arc<AppState>,
    flow_id: &str,
    node_id: &str,
    reason: &str,
) -> Result<(), RpcError> {
    continue_flow_node_by(state, flow_id, node_id, FLOW_USER, reason).await
}

/// `continue_flow_node`, recorded as done by `by`.
async fn continue_flow_node_by(
    state: &Arc<AppState>,
    flow_id: &str,
    node_id: &str,
    by: &str,
    reason: &str,
) -> Result<(), RpcError> {
    let fs = load_flow(state, flow_id)?;
    let node = fs.require_node(node_id)?.clone();
    let source = node["threadId"]
        .as_str()
        .filter(|_| matches!(node["status"].as_str(), Some("running" | "needs_you")))
        .ok_or_else(|| RpcError::new(format!("\"{node_id}\" is not running.")))?
        .to_string();
    let snapshot = flow_gate::snapshot_thread(state, &fs.run, &source, reason).await?;
    let _ = crate::rpc::orchestration::dispatch_command(
        state.clone(),
        json!({
            "type": "thread.turn.interrupt",
            "commandId": format!(
                "flow:{flow_id}:{node_id}:{}:continue",
                node["attempts"].as_u64().unwrap_or(0)
            ),
            "threadId": source,
            "requestedBy": "system",
            "createdAt": now_iso(),
        }),
    )
    .await;
    record_ledger(
        state,
        "node.continued",
        by,
        Some(flow_id),
        Some(node_id),
        json!({ "reason": reason, "from": source }),
    );
    spawn_flow_node(state, flow_id, node_id, Some(&snapshot)).await?;
    tick_flow(state, flow_id).await
}

async fn retry_flow_node(
    state: &Arc<AppState>,
    flow_id: &str,
    node_id: &str,
) -> Result<(), RpcError> {
    let mut fs = load_flow(state, flow_id)?;
    let node = fs.require_node(node_id)?.clone();
    if !matches!(node["status"].as_str(), Some("failed" | "needs_you")) {
        return Err(RpcError::new(format!("\"{node_id}\" has not failed.")));
    }
    if fs.run["status"].as_str() == Some("failed") {
        save_flow_run(
            state,
            &fs.run,
            json!({ "status": "running", "statusReason": null, "consecutiveFailures": 0 }),
        )?;
        fs = load_flow(state, flow_id)?;
    }
    if fs.run["status"].as_str() != Some("running") {
        return Err(RpcError::new(format!(
            "The flow is {}.",
            fs.run["status"].as_str().unwrap_or_default()
        )));
    }
    record_ledger(
        state,
        "node.retried",
        FLOW_USER,
        Some(flow_id),
        Some(node_id),
        Value::Null,
    );
    spawn_flow_node(state, flow_id, node_id, None).await?;
    tick_flow(state, flow_id).await
}

async fn apply_flow_action(state: &Arc<AppState>, payload: &Value) -> Result<Value, RpcError> {
    let flow_id = req_str(payload, "flowId")?;
    let action = req_str(payload, "action")?;
    {
        let _guard = FLOW_MUTATIONS.lock().await;
        match action {
            "pause" => {
                set_flow_run_status(state, flow_id, "paused", "flow.paused").await?;
            }
            "resume" => {
                set_flow_run_status(state, flow_id, "running", "flow.resumed").await?;
            }
            "cancel" => {
                if let Some(fs) =
                    set_flow_run_status(state, flow_id, "cancelled", "flow.cancelled").await?
                {
                    stop_running_flow_nodes(state, flow_id, &fs.nodes, "cancel").await;
                    refresh_flow_usage(state, flow_id)?;
                }
            }
            "approveEdge" => {
                let from = req_str(payload, "from")?;
                let to = req_str(payload, "to")?;
                let fs = load_flow(state, flow_id)?;
                let is_hold = fs.run["spec"]["edges"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|e| {
                        e["from"].as_str() == Some(from)
                            && e["to"].as_str() == Some(to)
                            && e["policy"].as_str() == Some("hold")
                    });
                if !is_hold {
                    return Err(RpcError::new(format!("No hold edge {from}->{to}.")));
                }
                flow_db(state)?
                    .upsert_flow_edge_approval(flow_id, &format!("{from}->{to}"), FLOW_USER)
                    .map_err(|e| RpcError::new(e.to_string()))?;
                record_ledger(
                    state,
                    "edge.approved",
                    FLOW_USER,
                    Some(flow_id),
                    Some(to),
                    json!({ "from": from, "to": to }),
                );
                if let Some(target) = fs
                    .node(to)
                    .filter(|n| n["status"].as_str() == Some("blocked"))
                {
                    save_flow_node(
                        state,
                        target,
                        json!({ "status": "pending", "statusReason": null }),
                    )?;
                }
                tick_flow(state, flow_id).await?;
            }
            "approveNode" => {
                let node_id = req_str(payload, "nodeId")?;
                let fs = load_flow(state, flow_id)?;
                if fs.require_node(node_id)?["status"].as_str() != Some("needs_you") {
                    return Err(RpcError::new(format!(
                        "\"{node_id}\" is not waiting for review."
                    )));
                }
                record_ledger(
                    state,
                    "node.approved",
                    FLOW_USER,
                    Some(flow_id),
                    Some(node_id),
                    Value::Null,
                );
                apply_flow_node_decision(state, flow_id, node_id, NodeDecision::Settle, json!({}))
                    .await?;
                tick_flow(state, flow_id).await?;
            }
            "retryNode" => {
                let node_id = req_str(payload, "nodeId")?;
                retry_flow_node(state, flow_id, node_id).await?;
            }
            "continueNode" => {
                let node_id = req_str(payload, "nodeId")?;
                continue_flow_node(state, flow_id, node_id, "asked by the user").await?;
            }
            "rerunGate" => {
                let node_id = req_str(payload, "nodeId")?;
                let fs = load_flow(state, flow_id)?;
                let node = fs.require_node(node_id)?.clone();
                if !fs.spec_node(node_id)["gate"].is_object() {
                    return Err(RpcError::new(format!("\"{node_id}\" has no gate.")));
                }
                if node["status"].as_str() != Some("needs_you") {
                    return Err(RpcError::new(format!(
                        "\"{node_id}\" is not waiting for review."
                    )));
                }
                record_ledger(
                    state,
                    "gate.rerun",
                    FLOW_USER,
                    Some(flow_id),
                    Some(node_id),
                    Value::Null,
                );
                save_flow_node(state, &node, json!({ "status": "gating" }))?;
                // The gate can take minutes: it runs in the background and applies its result
                // under the flow lock when it finishes; the view shows the step as gating.
                flow_gate::spawn_gate(state, flow_id, node_id);
            }
            other => {
                return Err(RpcError::with_code(
                    format!("Unknown flow action: {other}"),
                    "INVALID_INPUT",
                ));
            }
        }
    }
    let view = flow_db(state)?
        .get_flow_run_view(flow_id)
        .map_err(|e| RpcError::new(e.to_string()))?
        .unwrap_or(Value::Null);
    Ok(json!({ "view": view }))
}

/// Creates the run and its nodes, records `flow.started`, and ticks once before returning
/// the view (TypeScript `FlowService.start`).
/// TypeScript `FLOW_MAX_NESTING_DEPTH`.
pub(crate) const FLOW_MAX_NESTING_DEPTH: u64 = 2;

/// The bundled templates as an agent picks them: id, title and description.
pub(crate) fn flow_templates_for_agent() -> Value {
    let templates: Vec<Value> = flow_templates()
        .iter()
        .map(|t| json!({ "id": t["id"], "title": t["title"], "description": t["description"] }))
        .collect();
    json!({ "templates": templates })
}

/// The flow a thread is a step of, with that step (TypeScript `nodeForThread`).
pub(crate) fn flow_node_for_thread(
    state: &AppState,
    thread_id: &str,
) -> Result<Option<(Value, Value)>, RpcError> {
    let found = flow_db(state)?
        .flow_node_for_thread(thread_id)
        .map_err(|e| RpcError::new(format!("Could not find the flow node. {e}")))?;
    let Some((flow_id, node_id)) = found else {
        return Ok(None);
    };
    let fs = load_flow(state, &flow_id)?;
    let node = fs.require_node(&node_id)?.clone();
    Ok(Some((fs.run, node)))
}

/// A flow and its steps, as `flow.get` returns them.
pub(crate) fn flow_view(state: &AppState, flow_id: &str) -> Result<Option<Value>, RpcError> {
    flow_db(state)?
        .get_flow_run_view(flow_id)
        .map_err(|e| RpcError::new(e.to_string()))
}

/// TypeScript `submitHandoff`: stores a running step's handoff for the steps after it and
/// returns the step.
pub(crate) async fn submit_flow_handoff(
    state: &Arc<AppState>,
    thread_id: &str,
    handoff: &Value,
) -> Result<Value, RpcError> {
    let _guard = FLOW_MUTATIONS.lock().await;
    let (run, node) = flow_node_for_thread(state, thread_id)?
        .ok_or_else(|| RpcError::new("This thread is not a flow node."))?;
    let status = node["status"].as_str().unwrap_or_default();
    if status != "running" {
        return Err(RpcError::new(format!(
            "The node is {status}; a handoff is only accepted while it runs."
        )));
    }
    let node_id = node["nodeId"].as_str().unwrap_or_default().to_string();
    let taint = if node["taint"] == "untrusted" {
        "untrusted"
    } else {
        "internal"
    };
    let content = serde_json::to_string_pretty(handoff).unwrap_or_default();
    let handle = flow_db(state)?
        .put_ledger_handle(
            "h",
            &content,
            "application/json",
            &format!("node:{node_id}"),
            taint,
            thread_id,
        )
        .map_err(|e| RpcError::new(format!("Could not store the handoff. {e}")))?;
    let saved = save_flow_node(state, &node, json!({ "handoff": handoff }))?;
    record_ledger(
        state,
        "handoff.submitted",
        thread_id,
        run["id"].as_str(),
        Some(&node_id),
        json!({ "handle": handle }),
    );
    Ok(saved)
}

/// TypeScript `continueNode` for a step's own agent.
pub(crate) async fn continue_flow_step(
    state: &Arc<AppState>,
    flow_id: &str,
    node_id: &str,
    by: &str,
    reason: &str,
) -> Result<(), RpcError> {
    let _guard = FLOW_MUTATIONS.lock().await;
    continue_flow_node_by(state, flow_id, node_id, by, reason).await
}

/// TypeScript `ForkContinue.forkContinue`: moves a thread into a clean thread that starts from
/// a snapshot of it, and returns the new thread's id.
pub(crate) async fn fork_continue_thread(
    state: &Arc<AppState>,
    thread_id: &str,
    reason: &str,
) -> Result<String, RpcError> {
    let thread = flow_db(state)?
        .get_thread_json(thread_id)
        .map_err(|e| RpcError::new(e.to_string()))?
        .ok_or_else(|| RpcError::new(format!("Thread \"{thread_id}\" was not found.")))?;
    let scope = json!({ "projectId": thread["projectId"] });
    let text = flow_gate::snapshot_thread(state, &scope, thread_id, reason).await?;
    let messages = thread["messages"].as_array().map_or(0, Vec::len);
    let now = now_iso();
    let digest = {
        use sha2::{Digest, Sha256};
        let hash = Sha256::digest(format!("{thread_id}:{messages}:{now}").as_bytes());
        hash.iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    let next_id = format!("fc-{}", &digest[..32]);
    let key = format!("fork-continue:{next_id}");
    super::orchestration::dispatch_command(
        state.clone(),
        json!({
            "type": "thread.create",
            "commandId": format!("{key}:thread-create"),
            "threadId": next_id,
            "projectId": thread["projectId"],
            "title": thread["title"],
            "creationSource": "fork_continue",
            "sourceThreadId": thread_id,
            "modelSelection": thread["modelSelection"],
            "runtimeMode": thread["runtimeMode"],
            "interactionMode": thread["interactionMode"],
            "envMode": thread["envMode"],
            "branch": thread["branch"],
            "worktreePath": thread["worktreePath"],
            "createdAt": now,
        }),
    )
    .await
    .map_err(|e| RpcError::new(format!("Could not create the clean thread. {}", e.message)))?;
    super::orchestration::dispatch_command(
        state.clone(),
        json!({
            "type": "thread.turn.start",
            "commandId": format!("{key}:turn-start"),
            "threadId": next_id,
            "message": {
                "messageId": format!("{key}:message"),
                "role": "user",
                "text": text,
                "attachments": [],
            },
            "dispatchMode": "queue",
            "runtimeMode": thread["runtimeMode"],
            "interactionMode": thread["interactionMode"],
            "createdAt": now,
        }),
    )
    .await
    .map_err(|e| RpcError::new(format!("Could not start the clean thread. {}", e.message)))?;
    Ok(next_id)
}

/// Who started a flow and what its steps may do (TypeScript `FlowService.start` input).
pub(crate) struct FlowOrigin {
    pub started_by: String,
    /// The most a step's agent may do through the gateway; `None` leaves sessions as they are.
    pub capability_ceiling: Option<Vec<String>>,
    pub nesting_depth: u64,
}

async fn start_flow(state: &Arc<AppState>, payload: &Value) -> Result<Value, RpcError> {
    let origin = FlowOrigin {
        started_by: FLOW_USER.to_string(),
        capability_ceiling: None,
        nesting_depth: 0,
    };
    start_flow_as(state, payload, &origin).await
}

/// Starts a flow for `origin`. The payload is `flow.start`'s.
pub(crate) async fn start_flow_as(
    state: &Arc<AppState>,
    payload: &Value,
    origin: &FlowOrigin,
) -> Result<Value, RpcError> {
    let project_id = req_str(payload, "projectId")?;
    let ms = payload
        .get("modelSelection")
        .or_else(|| payload.get("defaultModelSelection"))
        .ok_or_else(|| RpcError::new("Flow: Select a model and reasoning effort."))?;
    validate_effort_value(ms, "Flow")?;
    let runtime_mode = payload
        .get("runtimeMode")
        .and_then(Value::as_str)
        .unwrap_or("approval-required");
    let spec = build_flow_spec_for_start(payload)?;
    let depths =
        flow_node_depths(&spec).ok_or_else(|| RpcError::new("The flow graph has a cycle."))?;
    let flow_id = format!("flow-{}", Uuid::new_v4());
    let now = now_iso();
    let run = json!({
        "id": flow_id,
        "projectId": project_id,
        "spec": spec,
        "status": "running",
        "statusReason": Value::Null,
        "modelSelection": ms,
        "runtimeMode": runtime_mode,
        "consecutiveFailures": 0,
        "startedBy": origin.started_by,
        "revision": 0,
        "createdAt": now,
        "updatedAt": now,
    });
    let mut run = run;
    if let Some(ceiling) = &origin.capability_ceiling {
        run["capabilityCeiling"] = json!(ceiling);
    }
    if origin.nesting_depth > 0 {
        run["nestingDepth"] = json!(origin.nesting_depth);
    }
    let nodes: Vec<Value> = spec["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n["id"].as_str())
        .map(|nid| {
            json!({
                "flowId": flow_id,
                "nodeId": nid,
                "status": "pending",
                "threadId": Value::Null,
                "attempts": 0,
                "depth": depths.get(nid).copied().unwrap_or(0),
                "statusReason": Value::Null,
                "handoff": Value::Null,
                "revision": 0,
                "updatedAt": now,
            })
        })
        .collect();
    {
        let guard = flow_db(state)?;
        guard
            .upsert_flow_run(&flow_id, project_id, "running", 0, &run.to_string())
            .map_err(|e| RpcError::new(e.to_string()))?;
        for node in &nodes {
            guard
                .upsert_flow_node(
                    &flow_id,
                    node["nodeId"].as_str().unwrap_or_default(),
                    "pending",
                    None,
                    0,
                    &node.to_string(),
                )
                .map_err(|e| RpcError::new(e.to_string()))?;
        }
    }
    record_ledger(
        state,
        "flow.started",
        &origin.started_by,
        Some(&flow_id),
        None,
        json!({ "name": spec["name"], "nodes": nodes.len() }),
    );
    {
        let _guard = FLOW_MUTATIONS.lock().await;
        tick_flow(state, &flow_id).await?;
    }
    flow_db(state)?
        .get_flow_run_view(&flow_id)
        .map_err(|e| RpcError::new(e.to_string()))?
        .ok_or_else(|| RpcError::new("Flow not found."))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn flow_templates_require_a_goal_and_preserve_branches_and_overrides() {
        for p in [
            json!({"template":"unknown","goal":"goal"}),
            json!({"template":"bugfix"}),
            json!({"goal":"goal"}),
        ] {
            assert!(build_flow_spec_for_start(&p).is_err());
        }
        let spec = build_flow_spec_for_start(
            &json!({"template":"architect-coder-qa","goal":"test","gateCmd":"verify",
            "nodeModels":{"coder":{"provider":"codex","model":"current","instanceId":"work"}}}),
        )
        .unwrap();
        assert_eq!(spec["nodes"][1]["gate"]["id"], "build");
        assert_eq!(spec["nodes"][1]["instanceId"], "work");
        assert_eq!(spec["edges"][2], json!({"from":"coder","to":"security"}));
        assert_eq!(spec["name"], "test");
        assert!(
            spec["nodes"][0]["prompt"]
                .as_str()
                .unwrap()
                .ends_with("Goal: test")
        );
        assert!(
            flow_previews()["templates"][0]["nodes"][0]
                .get("prompt")
                .is_none()
        );
    }

    #[test]
    fn flow_decisions_and_thread_ids_match_typescript() {
        assert_eq!(
            flow_node_thread_id("flow-abc", "plan", 1),
            "flow-8d46ff3a0fb01fc0089f2efed06ca354"
        );
        let run = |status: &str, failures: u64| {
            json!({
                "status": status,
                "consecutiveFailures": failures,
                "spec": {
                    "nodes": [{ "id": "a" }, { "id": "b" }],
                    "edges": [{ "from": "a", "to": "b", "policy": "hold" }],
                },
            })
        };
        let node = |id: &str, status: &str| json!({ "nodeId": id, "status": status });
        assert_eq!(
            decide_flow(
                &run("running", 0),
                &[node("a", "pending"), node("b", "pending")],
                &[]
            ),
            vec![FlowStep::Promote("a".into()), FlowStep::Spawn("a".into())]
        );
        assert_eq!(
            decide_flow(
                &run("running", 0),
                &[node("a", "settled"), node("b", "pending")],
                &[]
            ),
            vec![FlowStep::AwaitEdge {
                from: "a".into(),
                to: "b".into()
            }]
        );
        assert_eq!(
            decide_flow(
                &run("running", 0),
                &[node("a", "settled"), node("b", "pending")],
                &["a->b".into()]
            ),
            vec![FlowStep::Promote("b".into()), FlowStep::Spawn("b".into())]
        );
        assert_eq!(
            decide_flow(
                &run("running", 0),
                &[node("a", "failed"), node("b", "pending")],
                &[]
            ),
            vec![FlowStep::Fail(
                "No node can run: an upstream node failed.".into()
            )]
        );
        assert_eq!(
            decide_flow(
                &run("running", 3),
                &[node("a", "running"), node("b", "pending")],
                &[]
            ),
            vec![FlowStep::Fail(
                "Circuit breaker: 3 failures in a row.".into()
            )]
        );
        assert_eq!(
            decide_flow(
                &run("running", 0),
                &[node("a", "settled"), node("b", "settled")],
                &[]
            ),
            vec![FlowStep::Complete]
        );
        assert!(decide_flow(&run("paused", 0), &[], &[]).is_empty());

        let failed = || Err("The turn failed.".to_string());
        assert_eq!(
            decide_node_after_turn(None, 1, None, failed()),
            NodeDecision::Fail {
                reason: "The turn failed.".into()
            }
        );
        assert_eq!(
            decide_node_after_turn(Some("auto_refix"), 1, None, failed()),
            NodeDecision::Refix {
                failure: "The turn failed.".into()
            }
        );
        assert_eq!(
            decide_node_after_turn(Some("auto_refix"), 4, None, failed()),
            NodeDecision::NeedsYou {
                reason: "The turn failed.".into(),
                counts_as_failure: true
            }
        );
        assert_eq!(
            decide_node_after_turn(None, 1, None, Ok(())),
            NodeDecision::Settle
        );
        assert_eq!(
            decide_node_after_turn(Some("gate_hold"), 1, None, Ok(())),
            NodeDecision::NeedsYou {
                reason: "Waiting for review.".into(),
                counts_as_failure: false
            }
        );
    }

    #[tokio::test]
    async fn flow_waits_without_claiming_a_turn_and_retries_only_running_flows() {
        let (state, tmp) = test_state();
        gate_project(&state, &tmp);
        let mut pressured = (*state).clone();
        pressured.test_host_memory = Some((100, 85, None));
        let pressured = Arc::new(pressured);
        let request = json!({
            "projectId":"p-1","template":"bugfix","goal":"Verify admission",
            "modelSelection":{"provider":"codex","model":"gpt-5.4","options":{"reasoningEffort":"medium"}}
        });
        let start = start_flow(&pressured, &request).await.unwrap();
        let id = start["run"]["id"].as_str().unwrap();
        let read_node = |id: &str| {
            load_flow(&state, id)
                .unwrap()
                .require_node("reproduce")
                .unwrap()
                .clone()
        };
        let waiting = read_node(id);
        assert_eq!(waiting["status"], "ready");
        assert_eq!(waiting["attempts"], 0);
        assert!(waiting["threadId"].is_null());
        assert_eq!(
            waiting["statusReason"],
            "Host memory is under pressure; this step is queued."
        );
        assert!(!state
            .config
            .worktrees_dir
            .join(format!("flow-{id}"))
            .exists());
        {
            let _guard = FLOW_MUTATIONS.lock().await;
            tick_flow(&pressured, id).await.unwrap();
        }
        assert_eq!(read_node(id), waiting);
        let cancelled = start_flow(&pressured, &request).await.unwrap();
        let other = cancelled["run"]["id"].as_str().unwrap();
        apply_flow_action(&pressured, &json!({"flowId":other,"action":"cancel"}))
            .await
            .unwrap();
        {
            let _guard = FLOW_MUTATIONS.lock().await;
            tick_flow(&state, other).await.unwrap();
            tick_flow(&state, id).await.unwrap();
            tick_flow(&state, id).await.unwrap();
        }
        assert_eq!(read_node(other)["attempts"], 0);
        assert!(!ledger_kinds(&state, other).contains(&"node.started".into()));
        let running = read_node(id);
        assert_eq!(running["attempts"], 1);
        assert!(running["statusReason"].is_null());
        assert_eq!(running["threadId"], flow_node_thread_id(id, "reproduce", 1));
        assert_eq!(
            ledger_kinds(&state, id)
                .iter()
                .filter(|kind| kind.as_str() == "node.started")
                .count(),
            1
        );
        apply_flow_action(&state, &json!({"flowId":id,"action":"cancel"}))
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn flow_failed_turn_fails_node_and_flow_and_controls_match_typescript() {
        let (state, tmp) = test_state();
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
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
        let yaml = "version: flow-v1\nname: Demo\nnodes:\n  - id: plan\n    role: Planner\n    prompt: Plan it\n  - id: build\n    role: Builder\n    prompt: Build it\nedges:\n  - from: plan\n    to: build\n";
        let start = |state: Arc<AppState>| async move {
            call_unary(
                &state,
                "flow.start",
                json!({
                    "projectId": "p-1",
                    "spec": yaml,
                    "modelSelection": { "provider": "codex", "model": "gpt-5.4", "options": { "reasoningEffort": "medium" } },
                    "runtimeMode": "approval-required",
                }),
            )
            .await
            .expect("flow.start")
        };

        let view = start(state.clone()).await;
        let flow_id = view["run"]["id"].as_str().unwrap().to_string();
        assert_eq!(view["run"]["status"], "running");
        let plan = view["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["nodeId"] == "plan")
            .unwrap()
            .clone();
        let build = view["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["nodeId"] == "build")
            .unwrap()
            .clone();
        assert_eq!(plan["status"], "running");
        assert_eq!(plan["attempts"], 1);
        assert_eq!(
            plan["threadId"],
            flow_node_thread_id(&flow_id, "plan", 1).as_str()
        );
        assert!(plan["statusReason"].is_null());
        assert_eq!(plan["refixBase"], 0);
        assert_eq!(plan["freshRefixes"], false);
        assert!(plan["baselineRef"].is_null());
        assert!(plan["lastTurnId"].is_null());
        assert_eq!(
            (build["status"].clone(), build["depth"].clone()),
            (json!("pending"), json!(1))
        );

        // The step's turn fails: a manual node fails and nothing else can run.
        let thread_id = plan["threadId"].as_str().unwrap().to_string();
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .upsert_projection_turn(
                &thread_id,
                "turn-x",
                None,
                None,
                "error",
                &now,
                Some(&now),
                Some(&now),
                None,
                None,
                None,
                "[]",
            )
            .unwrap();
        reconcile_flow_node(&state, &flow_id, "plan", &thread_id)
            .await
            .expect("reconcile");
        let failed = call_unary(&state, "flow.get", json!({ "flowId": flow_id }))
            .await
            .unwrap();
        assert_eq!(failed["view"]["run"]["status"], "failed");
        assert_eq!(
            failed["view"]["run"]["statusReason"],
            "No node can run: an upstream node failed."
        );
        let plan = &failed["view"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["nodeId"] == "plan")
            .unwrap()
            .clone();
        assert_eq!(plan["status"], "failed");
        assert_eq!(plan["statusReason"], "The turn failed.");
        assert_eq!(plan["lastTurnId"], "turn-x");
        let err = call_unary(
            &state,
            "flow.action",
            json!({ "flowId": flow_id, "action": "pause" }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.message, "The flow is already failed.");

        // pause / resume / cancel on a live flow.
        let live = start(state.clone()).await["run"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let action = |a: &'static str| {
            let state = state.clone();
            let live = live.clone();
            async move {
                call_unary(
                    &state,
                    "flow.action",
                    json!({ "flowId": live, "action": a }),
                )
                .await
            }
        };
        assert_eq!(
            action("pause").await.unwrap()["view"]["run"]["status"],
            "paused"
        );
        assert_eq!(
            action("pause").await.unwrap()["view"]["run"]["status"],
            "paused"
        );
        assert_eq!(
            action("resume").await.unwrap()["view"]["run"]["status"],
            "running"
        );
        assert_eq!(
            action("cancel").await.unwrap()["view"]["run"]["status"],
            "cancelled"
        );
        assert_eq!(
            action("resume").await.unwrap_err().message,
            "The flow is already cancelled."
        );

        // Signed ledger: every flow event verifies and the export names the key.
        let verified = call_unary(&state, "ledger.verify", json!({}))
            .await
            .unwrap();
        assert_eq!(verified["intact"], true);
        // flow.started, node.started, node.failed, flow.failed, then the live flow's
        // flow.started, node.started, flow.paused, flow.resumed, flow.cancelled.
        assert_eq!(verified["count"], 9);
        let exported = call_unary(&state, "ledger.export", json!({}))
            .await
            .unwrap();
        let header: Value =
            serde_json::from_str(exported["jsonl"].as_str().unwrap().lines().next().unwrap())
                .unwrap();
        assert_eq!(header["algorithm"], "sha256+ed25519");
        assert!(
            header["publicKeyPem"]
                .as_str()
                .unwrap()
                .contains("BEGIN PUBLIC KEY")
        );
        assert!(
            state
                .config
                .state_dir
                .join("secrets")
                .join("ledger-ed25519-seed.bin")
                .is_file()
        );
    }

    fn git_in(dir: &std::path::Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?} failed");
    }

    /// A git project with one committed file, registered as project `p-1`.
    pub(crate) fn gate_project(state: &Arc<AppState>, tmp: &std::path::Path) -> std::path::PathBuf {
        let repo = tmp.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["config", "user.email", "test@example.com"]);
        git_in(&repo, &["config", "user.name", "Test"]);
        git_in(&repo, &["config", "core.autocrlf", "false"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        git_in(&repo, &["add", "."]);
        git_in(&repo, &["commit", "-q", "-m", "init"]);
        let now = now_iso();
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
                repo.to_str().unwrap(),
                None,
                "[]",
                false,
                None,
                &now,
                &now,
            )
            .unwrap();
        repo
    }

    /// A running one-step flow whose step has a gate, its baseline taken now, and the step's
    /// turn completed: what `reconcile_flow_node` sees when an agent finishes. Built directly in
    /// SQLite so no provider turn starts.
    async fn seed_gated_flow(
        state: &Arc<AppState>,
        repo: &std::path::Path,
        flow_id: &str,
        mode: &str,
        gate_cmd: &str,
    ) -> String {
        let now = now_iso();
        let thread_id = format!("flow-{flow_id}");
        let run = json!({
            "id": flow_id,
            "projectId": "p-1",
            "spec": {
                "version": "flow-v1",
                "name": "Gate",
                "nodes": [{
                    "id": "build",
                    "role": "Builder",
                    "prompt": "Build it",
                    "mode": mode,
                    "gate": {
                        "id": "tests",
                        "cmd": gate_cmd,
                        "resampleRate": 0,
                        "protectedPaths": ["tests/**"],
                    },
                }],
                "edges": [],
            },
            "status": "running",
            "statusReason": null,
            "modelSelection": { "provider": "codex", "model": "gpt-5.4" },
            "runtimeMode": "approval-required",
            "consecutiveFailures": 0,
            "startedBy": FLOW_USER,
            "revision": 0,
            "createdAt": now,
            "updatedAt": now,
        });
        let baseline = flow_gate::capture_gate_baseline(repo).await;
        assert!(baseline.is_some(), "baseline of a git project");
        let node = json!({
            "flowId": flow_id,
            "nodeId": "build",
            "status": "running",
            "threadId": thread_id,
            "attempts": 1,
            "refixBase": 0,
            "depth": 0,
            "statusReason": null,
            "handoff": null,
            "baselineRef": baseline,
            "lastTurnId": null,
            "revision": 0,
            "updatedAt": now,
        });
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.upsert_flow_run(flow_id, "p-1", "running", 0, &run.to_string())
            .unwrap();
        db.upsert_flow_node(
            flow_id,
            "build",
            "running",
            Some(&thread_id),
            0,
            &node.to_string(),
        )
        .unwrap();
        db.upsert_projection_turn(
            &thread_id,
            &format!("turn-{flow_id}"),
            None,
            None,
            "completed",
            &now,
            Some(&now),
            Some(&now),
            None,
            None,
            None,
            "[]",
        )
        .unwrap();
        thread_id
    }

    async fn wait_gate_done(state: &Arc<AppState>, flow_id: &str) -> Value {
        for _ in 0..600 {
            let fs = load_flow(state, flow_id).unwrap();
            let node = fs.node("build").unwrap().clone();
            if node["status"] != "gating" && !flow_gate::gate_in_flight(flow_id, "build") {
                return node;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("gate of {flow_id} did not finish");
    }

    fn ledger_kinds(state: &Arc<AppState>, flow_id: &str) -> Vec<String> {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        let rows: Vec<Value> = db
            .export_ledger_jsonl()
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        rows.into_iter()
            .filter(|r| r["flowId"].as_str() == Some(flow_id))
            .filter_map(|r| r["kind"].as_str().map(ToString::to_string))
            .collect()
    }

    #[tokio::test]
    async fn flow_steps_run_in_their_own_worktree_branch() {
        let (state, tmp) = test_state();
        let repo = gate_project(&state, &tmp);
        let run = json!({ "id": "flow-wt", "projectId": "p-1" });
        let (cwd, own) = flow_gate::ensure_flow_cwd(&state, &run).await.unwrap();
        assert!(own, "a git project gets its own worktree");
        assert_eq!(cwd, state.config.worktrees_dir.join("flow-flow-wt"));
        assert!(cwd.join("README.md").is_file());
        let branch = std::process::Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(&cwd)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&branch.stdout).trim(),
            "saint/flow-flow-wt"
        );
        // Second use reuses it, and the read-only lookup finds it too.
        assert_eq!(
            flow_gate::ensure_flow_cwd(&state, &run).await.unwrap(),
            (cwd.clone(), true)
        );
        assert_eq!(flow_gate::flow_cwd(&state, &run), Some(cwd));

        // A project folder that is not a git repository runs in place.
        let plain = tmp.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let now = now_iso();
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .upsert_project(
                "p-2",
                "project",
                "Plain",
                plain.to_str().unwrap(),
                None,
                "[]",
                false,
                None,
                &now,
                &now,
            )
            .unwrap();
        let plain_run = json!({ "id": "flow-plain", "projectId": "p-2" });
        assert_eq!(
            flow_gate::ensure_flow_cwd(&state, &plain_run)
                .await
                .unwrap(),
            (plain, false)
        );
        let _ = repo;
    }

    #[test]
    fn flow_spec_slug_matches_the_typescript_rules() {
        assert_eq!(flow_spec_slug("Fix the  Bug!!"), "fix-the-bug");
        assert_eq!(flow_spec_slug("--Ünïcode--"), "n-code");
        assert_eq!(flow_spec_slug("!!!"), "flow");
        assert_eq!(flow_spec_slug(&"a".repeat(80)).len(), 64);
    }

    #[test]
    fn quota_failover_matches_the_typescript_rules() {
        let spec = |extra: Value| {
            let mut spec = json!({ "allowedProviders": ["codex", "claudeAgent", "opencode"] });
            merge_json(&mut spec, extra);
            spec
        };
        let decide = |spec: &Value, node: Value, exhausted: &[&str]| {
            let exhausted: Vec<String> = exhausted.iter().map(|p| p.to_string()).collect();
            decide_flow_quota(spec, &node, "codex", &exhausted)
        };
        // Asks by default, switches on autopilot.
        assert!(matches!(
            decide(&spec(json!({})), json!({}), &[]),
            QuotaDecision::Ask { .. }
        ));
        assert_eq!(
            decide(&spec(json!({})), json!({ "mode": "autopilot" }), &[]),
            QuotaDecision::Switch {
                provider: "claudeAgent".into()
            }
        );
        // Never moves to weaker data terms and skips exhausted providers.
        let terms =
            spec(json!({ "dataTerms": { "codex": "no_training", "opencode": "zero_retention" } }));
        assert_eq!(
            decide(&terms, json!({ "onQuota": "switch" }), &["codex"]),
            QuotaDecision::Switch {
                provider: "opencode".into()
            }
        );
        let QuotaDecision::Wait { reason } = decide(
            &terms,
            json!({ "onQuota": "switch" }),
            &["codex", "opencode"],
        ) else {
            panic!("expected wait");
        };
        assert_eq!(
            reason,
            "codex ran out of quota and no allowed provider with the same data terms is left; trying again in 15 min."
        );
        assert!(matches!(
            decide(&spec(json!({})), json!({ "onQuota": "wait" }), &[]),
            QuotaDecision::Wait { .. }
        ));

        for (text, expected) in [
            (Some("You've hit your usage limit. Try again at 3pm."), true),
            (Some("429 Too Many Requests"), true),
            (Some("insufficient_quota"), true),
            (Some("TypeError: x is undefined"), false),
            (None, false),
        ] {
            assert_eq!(is_quota_error(text), expected, "{text:?}");
        }

        let terms = spec(
            json!({ "dataTerms": { "codex": "zero_retention", "claudeAgent": "standard", "opencode": "zero_retention" } }),
        );
        assert_eq!(
            flow_next_allowed_provider(&terms, "codex", &[]).as_deref(),
            Some("opencode")
        );
        assert_eq!(
            flow_next_allowed_provider(&terms, "codex", &["opencode".into()]),
            None
        );
        assert_eq!(
            flow_next_allowed_provider(&spec(json!({})), "codex", &["claudeAgent".into()])
                .as_deref(),
            Some("opencode")
        );
    }

    fn merge_json(target: &mut Value, extra: Value) {
        if let (Some(target), Value::Object(extra)) = (target.as_object_mut(), extra) {
            target.extend(extra);
        }
    }

    #[tokio::test]
    async fn failed_turn_out_of_quota_asks_or_waits_instead_of_refixing() {
        let (state, tmp) = test_state();
        let repo = gate_project(&state, &tmp);
        for (flow_id, on_quota, kind) in [
            ("flow-q1", None, "node.quota_ask"),
            ("flow-q2", Some("wait"), "node.quota_wait"),
        ] {
            let thread_id = seed_gated_flow(&state, &repo, flow_id, "auto_refix", "exit 0").await;
            let fs = load_flow(&state, flow_id).unwrap();
            if let Some(on_quota) = on_quota {
                let mut spec = fs.run["spec"].clone();
                spec["nodes"][0]["onQuota"] = json!(on_quota);
                save_flow_run(&state, &fs.run, json!({ "spec": spec })).unwrap();
            }
            let now = now_iso();
            {
                let db = state.db.as_ref().unwrap().lock().unwrap();
                db.upsert_projection_turn(
                    &thread_id,
                    &format!("turn-{flow_id}"),
                    None,
                    None,
                    "error",
                    &now,
                    Some(&now),
                    Some(&now),
                    None,
                    None,
                    None,
                    "[]",
                )
                .unwrap();
                db.upsert_thread_session(
                    &thread_id,
                    "error",
                    Some("codex"),
                    Some("codex"),
                    "approval-required",
                    None,
                    Some("429 Too Many Requests"),
                    &now,
                )
                .unwrap();
            }
            let keep_watching = reconcile_flow_node(&state, flow_id, "build", &thread_id)
                .await
                .expect("reconcile");
            assert!(!keep_watching, "{flow_id}");
            let fs = load_flow(&state, flow_id).unwrap();
            let node = fs.node("build").unwrap();
            assert_eq!(node["status"], "needs_you", "{flow_id}");
            assert_eq!(node["quotaExhausted"], json!(["codex"]), "{flow_id}");
            assert_eq!(node["attempts"], 1, "{flow_id}: no refix");
            assert_eq!(node["lastTurnId"], format!("turn-{flow_id}"));
            assert_eq!(
                node["quotaRetryAt"].is_string(),
                on_quota.is_some(),
                "{flow_id}"
            );
            assert!(
                ledger_kinds(&state, flow_id).iter().any(|k| k == kind),
                "{flow_id}"
            );
        }
    }

    #[test]
    fn failover_model_uses_the_probed_catalog_then_the_shared_default() {
        let (state, _tmp) = test_state();
        assert_eq!(
            flow_failover_model_selection(&state, "claudeAgent").unwrap(),
            json!({ "provider": "claudeAgent", "instanceId": "claudeAgent", "model": "claude-opus-5-5", "options": { "effort": "auto" } })
        );
        *state.provider_statuses_cache.write().unwrap() = Some((
            std::time::Instant::now(),
            json!([{ "instanceId": "codex", "models": [{ "slug": "gpt-live-1" }] }]),
        ));
        assert_eq!(
            flow_failover_model_selection(&state, "codex").unwrap()["model"],
            "gpt-live-1"
        );
        assert_eq!(
            flow_failover_model_selection(&state, "opencode").unwrap(),
            json!({ "provider": "opencode", "instanceId": "opencode", "model": "openai/gpt-5" })
        );
        assert!(flow_failover_model_selection(&state, "omp").is_err());
    }

    #[tokio::test]
    async fn cancelled_flow_records_the_last_turn_without_refix_or_gate() {
        let (state, tmp) = test_state();
        let repo = gate_project(&state, &tmp);
        for (flow_id, turn_state, reason) in [
            ("flow-x1", "interrupted", "The turn was interrupted."),
            (
                "flow-x2",
                "completed",
                "The flow ended before the gate ran.",
            ),
        ] {
            let thread_id = seed_gated_flow(&state, &repo, flow_id, "auto_refix", "exit 0").await;
            let fs = load_flow(&state, flow_id).unwrap();
            save_flow_run(&state, &fs.run, json!({ "status": "cancelled" })).unwrap();
            let now = now_iso();
            state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .upsert_projection_turn(
                    &thread_id,
                    &format!("turn-{flow_id}"),
                    None,
                    None,
                    turn_state,
                    &now,
                    Some(&now),
                    Some(&now),
                    None,
                    None,
                    None,
                    "[]",
                )
                .unwrap();

            for (index, tokens) in [120, 150].into_iter().enumerate() {
                flow_db(&state).unwrap().insert_thread_activity(
                    &format!("usage-{flow_id}-{index}"),
                    &thread_id,
                    Some(&format!("turn-{flow_id}")),
                    "info",
                    "context-window.updated",
                    "Claude usage updated",
                    &json!({"usage":{"input_tokens":tokens}}).to_string(),
                    None,
                    &now,
                ).unwrap();
            }
            if turn_state == "interrupted" {
                recover_ended_flow_nodes(&state).await.unwrap();
            } else {
            let keep_watching = reconcile_flow_node(&state, flow_id, "build", &thread_id)
                .await
                .expect("reconcile");
            assert!(!keep_watching, "{flow_id}: the watcher stops");
            }
            let view = call_unary(&state, "flow.get", json!({"flowId": flow_id})).await.unwrap();
            recover_ended_flow_nodes(&state).await.unwrap();
            let list = call_unary(&state, "flow.list", json!({})).await.unwrap();
            let listed = list["runs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["id"] == flow_id)
                .unwrap();
            assert_eq!(listed, &view["view"]["run"]);
            let fs = load_flow(&state, flow_id).unwrap();
            let node = fs.node("build").unwrap();
            assert_eq!(fs.run["status"], "cancelled", "{flow_id}");
            assert_eq!(fs.run["usage"]["tokensByThread"][&thread_id], 150);
            assert_eq!(node["status"], "failed", "{flow_id}");
            assert_eq!(node["statusReason"], reason, "{flow_id}");
            assert_eq!(node["attempts"], 1, "{flow_id}: no refix");
            assert_eq!(node["lastTurnId"], format!("turn-{flow_id}"));
            assert!(
                !flow_gate::gate_in_flight(flow_id, "build"),
                "{flow_id}: no gate"
            );
        }
    }

    #[tokio::test]
    async fn flow_gate_fails_then_rerun_passes_and_protected_edits_hold_the_step() {
        let (state, tmp) = test_state();
        let repo = gate_project(&state, &tmp);
        let pass_cmd = if cfg!(windows) {
            "if exist pass.txt (echo ok & exit 0) else (echo missing pass.txt & exit 1)"
        } else {
            "if [ -f pass.txt ]; then echo ok; else echo missing pass.txt; exit 1; fi"
        };

        // Manual step, gate fails: the step waits for the person with the gate's evidence.
        let thread_id = seed_gated_flow(&state, &repo, "flow-g1", "manual", pass_cmd).await;
        assert!(
            !reconcile_flow_node(&state, "flow-g1", "build", &thread_id)
                .await
                .unwrap()
        );
        assert_eq!(
            load_flow(&state, "flow-g1").unwrap().node("build").unwrap()["status"],
            "gating"
        );
        let node = wait_gate_done(&state, "flow-g1").await;
        assert_eq!(node["status"], "needs_you");
        assert_eq!(node["statusReason"], "Gate failed.");
        assert_eq!(node["lastTurnId"], "turn-flow-g1");
        let gate = &node["lastGate"];
        assert_eq!(gate["gateId"], "tests");
        assert_eq!(gate["passed"], false);
        assert_eq!(gate["exitCode"], 1);
        assert_eq!(gate["timedOut"], false);
        assert_eq!(gate["protectedEdits"], json!([]));
        let evidence = gate["evidence"].as_str().unwrap().to_string();
        assert!(evidence.starts_with("ev:"));
        let stored = call_unary(&state, "ledger.handle", json!({ "handle": evidence }))
            .await
            .unwrap();
        assert!(
            stored["handle"]["content"]
                .as_str()
                .unwrap()
                .contains("missing pass.txt")
        );
        let run = load_flow(&state, "flow-g1").unwrap().run;
        assert_eq!(run["status"], "running");
        assert_eq!(run["consecutiveFailures"], 1);

        // rerunGate needs a step that waits for review.
        let err = call_unary(
            &state,
            "flow.action",
            json!({ "flowId": "flow-g1", "action": "rerunGate", "nodeId": "nope" }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.message, "No node \"nope\" in this flow.");

        // The agent's fix lands; the person re-runs the gate and it passes.
        std::fs::write(repo.join("pass.txt"), "yes").unwrap();
        let view = call_unary(
            &state,
            "flow.action",
            json!({ "flowId": "flow-g1", "action": "rerunGate", "nodeId": "build" }),
        )
        .await
        .expect("rerunGate");
        assert_eq!(view["view"]["nodes"][0]["status"], "gating");
        let node = wait_gate_done(&state, "flow-g1").await;
        assert_eq!(node["status"], "settled");
        assert_eq!(node["lastGate"]["passed"], true);
        assert_eq!(node["lastGate"]["exitCode"], 0);
        assert_eq!(
            load_flow(&state, "flow-g1").unwrap().run["status"],
            "completed"
        );
        let err = call_unary(
            &state,
            "flow.action",
            json!({ "flowId": "flow-g1", "action": "rerunGate", "nodeId": "build" }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.message, "\"build\" is not waiting for review.");
        assert_eq!(
            ledger_kinds(&state, "flow-g1"),
            vec![
                "gate.started",
                "gate.finished",
                "node.needs_you",
                "gate.rerun",
                "gate.finished",
                "node.settled",
                "flow.completed"
            ]
        );

        // A passing gate after the step edited a protected path holds it for review.
        std::fs::create_dir_all(repo.join("tests")).unwrap();
        let thread_id = seed_gated_flow(&state, &repo, "flow-g2", "auto_refix", pass_cmd).await;
        std::fs::write(repo.join("tests").join("a.ts"), "edited").unwrap();
        reconcile_flow_node(&state, "flow-g2", "build", &thread_id)
            .await
            .unwrap();
        let node = wait_gate_done(&state, "flow-g2").await;
        // Edits made after the baseline count; the earlier untracked pass.txt is not protected.
        assert_eq!(node["status"], "needs_you");
        assert_eq!(
            node["statusReason"],
            "Edited protected files: tests/a.ts. Review the test diff."
        );
        assert_eq!(node["lastGate"]["passed"], true);
        assert_eq!(node["lastGate"]["protectedEdits"], json!(["tests/a.ts"]));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn flow_read_distinguishes_absence_from_corrupt_storage() {
        let (state, _tmp) = test_state();
        let input = json!({"flowId":"broken"});
        assert_eq!(call_unary(&state, "flow.get", input.clone()).await.unwrap(), json!({"view":null}));
        flow_db(&state).unwrap()
            .upsert_flow_run("broken", "p-1", "running", 1, "not-json")
            .unwrap();
        assert!(call_unary(&state, "flow.get", input).await.is_err());
        assert!(call_unary(&state, "flow.list", json!({})).await.is_err());
    }

    #[tokio::test]
    async fn flow_spend_is_metered_from_its_threads_and_budgets_stop_the_run() {
        let (state, _tmp) = test_state();
        let now = now_iso();
        let node_thread = "flow-0123456789abcdef";
        let old_thread = "flow-fedcba9876543210";
        let run = json!({
            "id": "flow-b1",
            "projectId": "p-1",
            "spec": {
                "version": "flow-v1",
                "name": "Budget",
                "nodes": [{ "id": "build", "role": "Builder", "prompt": "Build it", "mode": "auto" }],
                "edges": [],
                "budget": { "maxToolCalls": 2, "maxTokens": 100000 },
            },
            "status": "running",
            "statusReason": null,
            "consecutiveFailures": 0,
            "startedBy": FLOW_USER,
            "revision": 0,
            "createdAt": now,
            "updatedAt": now,
        });
        let node = json!({
            "flowId": "flow-b1",
            "nodeId": "build",
            "status": "running",
            "threadId": node_thread,
            "attempts": 2,
            "revision": 0,
            "updatedAt": now,
        });
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_flow_run("flow-b1", "p-1", "running", 0, &run.to_string())
                .unwrap();
            db.upsert_flow_node(
                "flow-b1",
                "build",
                "running",
                Some(node_thread),
                0,
                &node.to_string(),
            )
            .unwrap();
            // An earlier attempt ran on another thread; only the ledger remembers it.
            db.append_ledger_event(
                "node.started",
                FLOW_ACTOR,
                Some("flow-b1"),
                Some("build"),
                &json!({ "attempt": 1, "threadId": old_thread }).to_string(),
            )
            .unwrap();
            let activity = |id: &str, thread: &str, kind: &str, payload: Value| {
                db.insert_thread_activity(
                    id,
                    thread,
                    Some(id),
                    "info",
                    kind,
                    kind,
                    &payload.to_string(),
                    None,
                    &now,
                )
                .unwrap();
            };
            activity(
                "a1",
                old_thread,
                "context-window.updated",
                json!({ "usage": { "input_tokens": 1000, "output_tokens": 500,
                    "cache_creation_input_tokens": 500, "cache_read_input_tokens": 18000 } }),
            );
            activity(
                "a1-next",
                old_thread,
                "context-window.updated",
                json!({ "usage": { "input_tokens": 20000 } }),
            );
            activity("a2", old_thread, "tool.started", json!({}));
            activity(
                "a3",
                node_thread,
                "context-window.updated",
                json!({ "usedTokens": 10_000 }),
            );
            activity(
                "a4",
                node_thread,
                "context-window.updated",
                json!({ "tokenUsage": { "total": { "totalTokens": 30000 },
                    "last": { "totalTokens": 15000 } } }),
            );
            activity("a5", node_thread, "tool.started", json!({}));
            // Another flow's thread is not this run's spend.
            activity("a6", "flow-other", "tool.started", json!({}));
        }

        let _guard = FLOW_MUTATIONS.lock().await;
        assert!(refresh_flow_usage(&state, "flow-b1").unwrap());
        assert!(
            !refresh_flow_usage(&state, "flow-b1").unwrap(),
            "unchanged spend is not saved again"
        );
        let fs = load_flow(&state, "flow-b1").unwrap();
        assert_eq!(
            fs.run["usage"],
            json!({
                "tokensByThread": { old_thread: 40_000, node_thread: 30_000 },
                "toolCalls": 2,
                "subAgents": 0,
            })
        );
        assert!(decide_flow(&fs.run, &fs.nodes, &fs.approved_edges).is_empty());

        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .insert_thread_activity(
                "a7",
                node_thread,
                None,
                "info",
                "tool.started",
                "tool.started",
                "{}",
                None,
                &now,
            )
            .unwrap();
        tick_flow(&state, "flow-b1").await.unwrap();
        let fs = load_flow(&state, "flow-b1").unwrap();
        assert_eq!(fs.run["status"], "failed");
        assert_eq!(
            fs.run["statusReason"],
            "Tool-call budget of 2 exceeded (3)."
        );
        assert_eq!(
            flow_budget_overrun(
                &json!({ "maxTokens": 1_000_000 }),
                &json!({ "tokensByThread": { "a": 1_234_567 }, "toolCalls": 0, "subAgents": 0 }),
            )
            .as_deref(),
            Some("Token budget of 1,000,000 exceeded (1,234,567).")
        );
    }

    #[tokio::test]
    async fn flow_cancel_kills_the_whole_gate_process_tree() {
        let (state, tmp) = test_state();
        let repo = gate_project(&state, &tmp);
        // The marker is written by a grandchild of the gate's shell after a few seconds; it only
        // stays missing if cancel kills the whole tree, not just the shell.
        let slow_cmd = if cfg!(windows) {
            "cmd /d /c \"ping -n 5 127.0.0.1 >nul & echo done>marker.txt\""
        } else {
            "sh -c 'sleep 4; echo done > marker.txt'"
        };
        let thread_id = seed_gated_flow(&state, &repo, "flow-c1", "manual", slow_cmd).await;
        reconcile_flow_node(&state, "flow-c1", "build", &thread_id)
            .await
            .unwrap();
        for _ in 0..100 {
            if flow_gate::gate_in_flight("flow-c1", "build") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(flow_gate::gate_in_flight("flow-c1", "build"));
        // Let the gate's processes start before cancelling.
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        let started = std::time::Instant::now();
        let view = call_unary(
            &state,
            "flow.action",
            json!({ "flowId": "flow-c1", "action": "cancel" }),
        )
        .await
        .expect("cancel");
        assert_eq!(view["view"]["run"]["status"], "cancelled");
        for _ in 0..200 {
            if !flow_gate::gate_in_flight("flow-c1", "build") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!flow_gate::gate_in_flight("flow-c1", "build"));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "cancel stops the gate at once"
        );
        // Past the time the grandchild would have written its marker.
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        assert!(
            !repo.join("marker.txt").exists(),
            "the gate's grandchild survived cancel"
        );
        // The cancelled gate changes nothing on the step.
        let node = load_flow(&state, "flow-c1")
            .unwrap()
            .node("build")
            .unwrap()
            .clone();
        assert_eq!(node["status"], "gating");
        assert!(node.get("lastGate").map_or(true, Value::is_null));
        assert_eq!(
            ledger_kinds(&state, "flow-c1"),
            vec!["gate.started", "flow.cancelled"]
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    pub(crate) fn test_state() -> (Arc<AppState>, std::path::PathBuf) {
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
        let mut state = AppState::from_config(cfg);
        state.test_host_memory = Some((100, 20, None));
        (Arc::new(state), tmp)
    }

    async fn wait_for_automation_run(
        state: &Arc<AppState>,
        run_id: &str,
        until: impl Fn(&Value) -> bool,
    ) -> Value {
        for _ in 0..200 {
            let run = state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .get_automation_run_json(run_id)
                .unwrap()
                .unwrap();
            if until(&run) {
                return run;
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
        panic!("automation run {run_id} never reached the expected state");
    }

    async fn run_test_automation(state: &Arc<AppState>, extra: Value) -> Value {
        let mut payload = json!({
            "projectId": "p-1",
            "name": "Isolated",
            "prompt": "Run checks",
            "schedule": { "type": "manual" },
            "modelSelection": { "provider": "codex", "model": "gpt-5.4", "options": { "reasoningEffort": "medium" } },
            "enabled": false,
        });
        for (key, value) in extra.as_object().unwrap() {
            payload[key] = value.clone();
        }
        let created = call_unary(state, "automation.create", payload)
            .await
            .expect("create");
        let run = call_unary(
            state,
            "automation.runNow",
            json!({ "automationId": created["id"] }),
        )
        .await
        .expect("runNow");
        run["run"].clone()
    }

    #[tokio::test]
    async fn automation_environment_matches_typescript_for_each_worktree_mode() {
        let (state, tmp) = test_state();
        let plain = tmp.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let def = |mode: &str, ack: bool| {
            json!({
                "worktreeMode": mode,
                "acknowledgedRisks": if ack { json!(["local-checkout"]) } else { json!([]) },
            })
        };
        let go = || Ok(());
        // Outside a Git repository: `worktree` refuses, `auto` falls back only with consent.
        assert_eq!(
            automation_environment::resolve(&state, &def("worktree", true), &plain, go)
                .await
                .unwrap_err(),
            "Automation requires a Git worktree, but the project is not a Git repository."
        );
        assert_eq!(
            automation_environment::resolve(&state, &def("auto", false), &plain, go)
                .await
                .unwrap_err(),
            "Automation local checkout fallback requires an explicit acknowledgement (project is not a Git repository)."
        );
        let local = automation_environment::resolve(&state, &def("auto", true), &plain, go)
            .await
            .unwrap();
        assert_eq!(local.env_mode, "local");
        assert!(local.worktree_path.is_none());

        // A run cancelled before the worktree exists creates nothing.
        let repo = gate_project(&state, &tmp);
        let stop = || Err("cancelled".to_string());
        assert_eq!(
            automation_environment::resolve(&state, &def("worktree", false), &repo, stop)
                .await
                .unwrap_err(),
            "cancelled"
        );
        assert!(!state.config.home_dir.join("worktrees").exists());

        // Cleanup removes the worktree and its temporary branch.
        let made = automation_environment::resolve(&state, &def("auto", false), &repo, go)
            .await
            .unwrap();
        assert_eq!(made.env_mode, "worktree");
        let path = PathBuf::from(made.worktree_path.clone().unwrap());
        assert!(path.is_dir());
        automation_environment::cleanup(&repo, &made, "test").await;
        assert!(!path.exists());
        let branches =
            saint_git::run_git_with_env(&repo, &["branch", "--list", "saint/*"], None).unwrap();
        assert!(branches.trim().is_empty(), "{branches}");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn automation_run_envelope_matches_typescript_byte_for_byte() {
        // Expected texts come from TypeScript `buildAutomationRunEnvelope`.
        let expected: Value = serde_json::from_str(r#"{"heartbeat": "Automation: Review build\nAutomation ID: auto-1\nRun: scheduled, scheduled for 2026-07-23T09:00:00.000Z (last run: 2026-07-22T09:00:12.000Z, iteration 3/10)\nTurn scope: this user message is the automation-dispatched turn. These automation-only completion duties do not carry into later manual follow-up turns.\nThread scope: this is the thread the automation drives; it may also carry the user's own turns.\nMemory (persistent across runs — replace it via saint_update_automation_memory {\"memory\": \"...\"} before finishing):\nLast build was green.\n\nBefore finishing, call saint_report_automation_result. Use decision \"silent\" when nothing needs the user's attention; otherwise use \"notify\". You may call saint_cancel_automation on this automation when it is no longer needed.\n\n---\n\nInspect the latest build.", "standalone": "Automation: Review build\nAutomation ID: auto-1\nRun: scheduled, scheduled for 2026-07-23T09:00:00.000Z (last run: never, iteration 3/∞)\nTurn scope: this user message is the automation-dispatched turn. These automation-only completion duties do not carry into later manual follow-up turns.\nMemory (persistent across runs — replace it via saint_update_automation_memory {\"memory\": \"...\"} before finishing):\nLast build was green.\n\nBefore finishing, call saint_report_automation_result with a concise title and summary. Use decision \"notify\" unless the successful run genuinely requires no user attention. You may call saint_cancel_automation on this automation when it is no longer needed.\n\n---\n\nInspect the latest build.", "dedicated": "Automation: Review build\nAutomation ID: auto-1\nRun: scheduled, scheduled for 2026-07-23T09:00:00.000Z (last run: never, iteration 3/10)\nTurn scope: this user message is the automation-dispatched turn. These automation-only completion duties do not carry into later manual follow-up turns.\nThread scope: this thread belongs to this automation and is reused by every run, so earlier runs are above and your work stays visible to the next one.\nMemory (persistent across runs — replace it via saint_update_automation_memory {\"memory\": \"...\"} before finishing):\n(empty)\n\nBefore finishing, call saint_report_automation_result. Use decision \"silent\" when nothing needs the user's attention; otherwise use \"notify\". You may call saint_cancel_automation on this automation when it is no longer needed.\n\n---\n\nInspect the latest build."}"#).unwrap();
        for mode in ["heartbeat", "standalone", "dedicated"] {
            let definition = json!({
                "id": "auto-1",
                "name": "Review build",
                "mode": mode,
                "prompt": "Inspect the latest build.",
                "iterationCount": 2,
                "maxIterations": if mode == "standalone" { Value::Null } else { json!(10) },
            });
            let run = json!({
                "trigger": { "type": "scheduled" },
                "scheduledFor": "2026-07-23T09:00:00.000Z",
                "permissionSnapshot": { "iterationNumber": 3 },
            });
            let memory = if mode == "dedicated" {
                ""
            } else {
                "Last build was green."
            };
            let last = (mode == "heartbeat").then_some("2026-07-22T09:00:12.000Z");
            assert_eq!(
                automation_envelope::build(&definition, &run, memory, last),
                expected[mode].as_str().unwrap(),
                "{mode}"
            );
        }
    }

    #[tokio::test]
    async fn automation_runs_get_their_own_worktree_and_need_consent_for_the_checkout() {
        let (state, tmp) = test_state();
        let repo = gate_project(&state, &tmp);
        std::fs::write(repo.join("README.md"), "hello\nuncommitted\n").unwrap();

        let run = run_test_automation(&state, json!({ "worktreeMode": "worktree" })).await;
        let thread_id = run["threadId"].as_str().unwrap().to_string();
        let mut created = None;
        for _ in 0..200 {
            created = state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .list_orchestration_events_by_stream("thread", &thread_id)
                .unwrap()
                .into_iter()
                .find(|row| row.event_type == "thread.created");
            if created.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
        let payload: Value =
            serde_json::from_str(&created.expect("thread.created").payload_json).unwrap();
        assert_eq!(payload["envMode"], "worktree");
        assert_eq!(payload["creationSource"], "automation_run");
        assert!(payload["title"]
            .as_str()
            .unwrap()
            .starts_with("Isolated - "));
        let branch = payload["branch"].as_str().unwrap();
        assert!(branch.starts_with("saint/"), "{branch}");
        let worktree = PathBuf::from(payload["worktreePath"].as_str().unwrap());
        assert_eq!(payload["associatedWorktreePath"], payload["worktreePath"]);
        assert_eq!(payload["associatedWorktreeBranch"], payload["branch"]);
        assert_eq!(payload["associatedWorktreeRef"].as_str().unwrap().len(), 40);
        // The run's turn carries the automation envelope, not the bare prompt.
        let mut sent = None;
        for _ in 0..200 {
            sent = state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .list_orchestration_events_by_stream("thread", &thread_id)
                .unwrap()
                .into_iter()
                .find(|row| row.event_type == "thread.message-sent");
            if sent.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
        let sent: Value = serde_json::from_str(&sent.expect("message sent").payload_json).unwrap();
        let text = sent["text"].as_str().unwrap();
        assert!(text.starts_with("Automation: "), "{text}");
        assert!(
            text.contains("call saint_report_automation_result"),
            "{text}"
        );
        assert!(text.contains("Memory (persistent across runs"), "{text}");
        assert!(text.contains("\n---\n\n"), "{text}");
        // The checkout's uncommitted edit is carried into the worktree, not changed in place.
        assert_eq!(
            std::fs::read_to_string(worktree.join("README.md")).unwrap(),
            "hello\nuncommitted\n"
        );

        // `local` without the acknowledgement is refused before any thread exists.
        let refused = run_test_automation(&state, json!({ "worktreeMode": "local" })).await;
        let refused = wait_for_automation_run(&state, refused["id"].as_str().unwrap(), |run| {
            run["status"] == "failed"
        })
        .await;
        assert_eq!(
            refused["error"],
            "Automation local checkout fallback requires an explicit acknowledgement."
        );

        // A failing setup script removes the worktree it was given.
        let worktrees_before = std::fs::read_dir(state.config.home_dir.join("worktrees"))
            .map(|dir| dir.count())
            .unwrap_or(0);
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
                repo.to_str().unwrap(),
                None,
                r#"[{"id":"setup","name":"Setup","command":"exit 4","icon":"configure","runOnWorktreeCreate":true}]"#,
                false,
                None,
                &now_iso(),
                &now_iso(),
            )
            .unwrap();
        if !cfg!(windows) {
            let failed = run_test_automation(&state, json!({ "worktreeMode": "worktree" })).await;
            let failed = wait_for_automation_run(&state, failed["id"].as_str().unwrap(), |run| {
                run["status"] == "failed"
            })
            .await;
            assert_eq!(
                failed["error"],
                "Automation worktree setup failed: Command exited with code 4."
            );
            let worktrees_after = std::fs::read_dir(state.config.home_dir.join("worktrees"))
                .map(|dir| dir.count())
                .unwrap_or(0);
            assert_eq!(worktrees_after, worktrees_before);
        }
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn lagged_project_agent_subscription_resnapshots_and_filters_other_hubs() {
        let (state, tmp) = test_state();
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .upsert_project(
                "hub",
                "group",
                "Test",
                tmp.to_str().unwrap(),
                None,
                "[]",
                false,
                None,
                &now,
                &now,
            )
            .unwrap();
        let (initial, rx) = crate::project_agent::subscribe_with_snapshot(&state, "hub").unwrap();
        for _ in 0..256 {
            state
                .events
                .project_agent
                .send(json!({"projectId":"other"}))
                .unwrap();
        }
        let (tx, mut output) = mpsc::channel(8);
        let RpcOutcome::Stream(handle) = spawn_filtered_project_agent_stream(
            state.clone(),
            "hub".into(),
            initial,
            rx,
            "test".into(),
            tx,
        ) else {
            panic!("stream expected")
        };
        let next = |raw: String| serde_json::from_str::<Value>(&raw).unwrap()["values"][0].clone();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            for _ in 0..2 {
                let event = next(output.recv().await.unwrap());
                assert_eq!(event["type"], "snapshot");
                assert_eq!(event["overview"]["projectId"], "hub");
            }
            for project_id in [None, Some("other"), Some("hub")] {
                state
                    .events
                    .project_agent
                    .send(
                        json!({"type":"thread-index-upserted","projectId":project_id,"threads":[]}),
                    )
                    .unwrap();
            }
            assert_eq!(next(output.recv().await.unwrap())["projectId"], "hub");
        })
        .await
        .unwrap();
        drop(output);
        tokio::time::timeout(std::time::Duration::from_secs(3), handle)
            .await
            .expect("closed socket should release the receiver")
            .unwrap();
        assert_eq!(state.events.project_agent.receiver_count(), 0);
        let _ = std::fs::remove_dir_all(tmp);
    }

    async fn call_unary(
        state: &Arc<AppState>,
        method: &str,
        payload: Value,
    ) -> Result<Value, RpcError> {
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
            db.upsert_project(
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
                // The fixture project is not a Git repository, so the run needs the
                // local-checkout acknowledgement like in TypeScript.
                "acknowledgedRisks": ["local-checkout"],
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
        assert_eq!(resolved["definition"]["completionPolicyVersion"], 1);

        let run_now = call_unary(
            &state,
            "automation.runNow",
            json!({ "automationId": auto_id }),
        )
        .await
        .expect("runNow");
        let run_id = run_now["run"]["id"].as_str().unwrap().to_string();
        assert_eq!(run_now["run"]["status"], "running");
        // Permission snapshot parity with the TypeScript server.
        let snapshot = &run_now["run"]["permissionSnapshot"];
        assert_eq!(snapshot["completionPolicyVersion"], 1);
        assert_eq!(snapshot["settingsRevision"], 0);
        assert!(run_now["run"]["claimedBy"].is_null());
        // The run thread gets the same orchestration events the TypeScript server writes.
        let run_thread_id = run_now["run"]["threadId"].as_str().unwrap().to_string();
        let mut event_types: Vec<String> = Vec::new();
        for _ in 0..100 {
            event_types = state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .list_orchestration_events_by_stream("thread", &run_thread_id)
                .unwrap()
                .into_iter()
                .map(|row| row.event_type)
                .collect();
            if event_types.iter().any(|t| t == "thread.session-set") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
        for expected in [
            "thread.created",
            "thread.message-sent",
            "thread.turn-start-requested",
            "thread.session-set",
        ] {
            assert!(
                event_types.iter().any(|t| t == expected),
                "missing {expected} in {event_types:?}"
            );
        }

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
        let interrupt_events = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .list_orchestration_events_by_stream("thread", &run_thread_id)
            .unwrap()
            .into_iter()
            .filter(|row| row.event_type == "thread.turn-interrupt-requested")
            .count();
        assert_eq!(
            interrupt_events, 1,
            "cancelRun records the interrupt like the TypeScript server"
        );

        // Ledger export + handle
        let handle_id = {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.append_ledger_event(
                "flow.started",
                "user",
                Some("flow-1"),
                None,
                r#"{"ok":true}"#,
            )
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
