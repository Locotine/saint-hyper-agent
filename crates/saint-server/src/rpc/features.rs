//! Native RPC handlers for `terminal.*`, `todo.*`, `automation.*`, `flow.*`,
//! `ledger.*`, `sap.*`, `cyberSecurity.*`, and `projectAgent.*`.

use std::{path::Path, sync::Arc};

use chrono::Utc;
use saint_terminal::TerminalOpenOptions;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::{
    AppState,
    rpc::{spawn_broadcast_stream, validate_effort_value},
    rpc_ws::{RpcError, RpcOutcome},
};

fn req_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::new(format!("Missing required field: {key}")))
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

pub async fn handle(
    state: Arc<AppState>,
    method: &str,
    payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
) -> RpcOutcome {
    match method {
        // --- Streaming subscriptions ---
        "terminal.subscribeEvents" => {
            spawn_broadcast_stream(state.terminal.subscribe(), request_id, out_tx)
        }
        "todo.subscribe" => spawn_broadcast_stream(state.events.todos.subscribe(), request_id, out_tx),
        "automation.subscribe" => {
            spawn_broadcast_stream(state.events.automations.subscribe(), request_id, out_tx)
        }
        "projectAgent.subscribe" => {
            spawn_broadcast_stream(state.events.lifecycle.subscribe(), request_id, out_tx)
        }

        // --- Terminal PTY ---
        "terminal.open" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("default").to_string();
            let terminal_id = payload.get("terminalId").and_then(Value::as_str).unwrap_or("default").to_string();
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or(".").to_string();
            let cols = payload.get("cols").and_then(Value::as_u64).unwrap_or(120) as u16;
            let rows = payload.get("rows").and_then(Value::as_u64).unwrap_or(32) as u16;
            let shell = payload.get("shell").and_then(Value::as_str).map(ToString::to_string);
            let res = state
                .terminal
                .open(TerminalOpenOptions {
                    thread_id,
                    terminal_id,
                    cwd,
                    shell,
                    cols,
                    rows,
                    env: None,
                    initial_command: None,
                })
                .map(|s| serde_json::to_value(s).unwrap_or_else(|_| json!({})))
                .map_err(|e| RpcError::new(e.to_string()));
            RpcOutcome::Unary(res)
        }
        "terminal.write" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("default");
            let terminal_id = payload.get("terminalId").and_then(Value::as_str).unwrap_or("default");
            let data = payload.get("data").and_then(Value::as_str).unwrap_or("");
            RpcOutcome::Unary(
                state
                    .terminal
                    .write(thread_id, terminal_id, data)
                    .map(|_| json!({ "ok": true }))
                    .map_err(|e| RpcError::new(e.to_string())),
            )
        }
        "terminal.resize" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("default");
            let terminal_id = payload.get("terminalId").and_then(Value::as_str).unwrap_or("default");
            let cols = payload.get("cols").and_then(Value::as_u64).unwrap_or(120) as u16;
            let rows = payload.get("rows").and_then(Value::as_u64).unwrap_or(32) as u16;
            RpcOutcome::Unary(
                state
                    .terminal
                    .resize(thread_id, terminal_id, cols, rows)
                    .map(|_| json!({ "ok": true }))
                    .map_err(|e| RpcError::new(e.to_string())),
            )
        }
        "terminal.clear" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("default");
            let terminal_id = payload.get("terminalId").and_then(Value::as_str).unwrap_or("default");
            RpcOutcome::Unary(
                state
                    .terminal
                    .clear(thread_id, terminal_id)
                    .map(|_| json!({ "ok": true }))
                    .map_err(|e| RpcError::new(e.to_string())),
            )
        }
        "terminal.restart" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("default");
            let terminal_id = payload.get("terminalId").and_then(Value::as_str).unwrap_or("default");
            let cwd = payload.get("cwd").and_then(Value::as_str).map(ToString::to_string);
            let cols = payload.get("cols").and_then(Value::as_u64).map(|v| v as u16);
            let rows = payload.get("rows").and_then(Value::as_u64).map(|v| v as u16);
            RpcOutcome::Unary(
                state
                    .terminal
                    .restart(thread_id, terminal_id, cwd, cols, rows)
                    .map(|s| serde_json::to_value(s).unwrap_or_else(|_| json!({})))
                    .map_err(|e| RpcError::new(e.to_string())),
            )
        }
        "terminal.close" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("default");
            let terminal_id = payload.get("terminalId").and_then(Value::as_str);
            let delete_history = payload.get("deleteHistory").and_then(Value::as_bool).unwrap_or(false);
            let _ = delete_history;
            RpcOutcome::Unary(
                state
                    .terminal
                    .close(thread_id, terminal_id)
                    .map(|_| json!({ "ok": true }))
                    .map_err(|e| RpcError::new(e.to_string())),
            )
        }
        "terminal.ackOutput" => RpcOutcome::Unary(Ok(json!({ "ok": true }))),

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
                let priority = payload.get("priority").and_then(Value::as_str).unwrap_or("none");
                let project_id = payload.get("projectId").and_then(Value::as_str);
                let due_date = payload.get("dueDate").and_then(Value::as_str);
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let todo = db
                    .lock()
                    .unwrap()
                    .create_todo(&id, title, notes, priority, project_id, due_date)
                    .map_err(|e| RpcError::new(e.to_string()))?;
                let _ = state.events.todos.send(json!({ "type": "upserted", "todo": todo }));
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
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let updated = db
                    .lock()
                    .unwrap()
                    .update_todo(id, title, notes, priority, completed)
                    .map_err(|e| RpcError::new(e.to_string()))?
                    .ok_or_else(|| RpcError::new(format!("Todo not found: {id}")))?;
                let _ = state.events.todos.send(json!({ "type": "upserted", "todo": updated }));
                Ok(updated)
            })();
            RpcOutcome::Unary(res)
        }
        "todo.delete" => {
            let res = (|| {
                let id = req_str(&payload, "id")?;
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let deleted = db
                    .lock()
                    .unwrap()
                    .delete_todo(id)
                    .map_err(|e| RpcError::new(e.to_string()))?;
                let _ = state.events.todos.send(json!({ "type": "removed", "id": id }));
                Ok(json!({ "deleted": deleted }))
            })();
            RpcOutcome::Unary(res)
        }

        // --- Automations ---
        "automation.create" => {
            let res = (|| {
                let project_id = req_str(&payload, "projectId")?;
                let name = req_str(&payload, "name")?;
                let prompt = req_str(&payload, "prompt")?;
                let mode = payload.get("mode").and_then(Value::as_str).unwrap_or("standalone");
                let model_selection = payload
                    .get("modelSelection")
                    .ok_or_else(|| RpcError::new("Automation: Select a model and reasoning effort."))?;
                if mode != "heartbeat" {
                    validate_effort_value(model_selection, "Automation")?;
                }
                let id = format!("automation:{}", Uuid::new_v4());
                let schedule = payload.get("schedule").cloned().unwrap_or_else(|| json!({ "type": "manual" }));
                let enabled = payload.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                let runtime_mode = payload.get("runtimeMode").and_then(Value::as_str).unwrap_or("approval-required");
                let interaction_mode = payload.get("interactionMode").and_then(Value::as_str).unwrap_or("default");
                let worktree_mode = payload.get("worktreeMode").and_then(Value::as_str).unwrap_or("auto");
                let target_thread_id = payload.get("targetThreadId").and_then(Value::as_str);
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let created = db
                    .lock()
                    .unwrap()
                    .create_automation(
                        &id,
                        project_id,
                        name,
                        prompt,
                        &schedule.to_string(),
                        enabled,
                        &model_selection.to_string(),
                        runtime_mode,
                        interaction_mode,
                        worktree_mode,
                        mode,
                        target_thread_id,
                    )
                    .map_err(|e| RpcError::new(e.to_string()))?;
                let _ = state.events.automations.send(json!({ "type": "upserted", "automation": created }));
                Ok(created)
            })();
            RpcOutcome::Unary(res)
        }
        "automation.list" => {
            let items = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_automations_json().ok())
                .unwrap_or_default();
            RpcOutcome::Unary(Ok(json!({ "definitions": items, "runs": [] })))
        }
        "automation.update" => {
            let res = (|| {
                let id = req_str(&payload, "id")?;
                let model_json = if let Some(ms) = payload.get("modelSelection") {
                    validate_effort_value(ms, "Automation")?;
                    Some(ms.to_string())
                } else {
                    None
                };
                let name = payload.get("name").and_then(Value::as_str);
                let prompt = payload.get("prompt").and_then(Value::as_str);
                let enabled = payload.get("enabled").and_then(Value::as_bool);
                if let Some(db) = &state.db {
                    db.lock()
                        .unwrap()
                        .update_automation_fields(id, name, prompt, enabled, model_json.as_deref())
                        .map_err(|e| RpcError::new(e.to_string()))?;
                }
                Ok(json!({ "ok": true, "id": id }))
            })();
            RpcOutcome::Unary(res)
        }
        "automation.delete" => {
            let res = (|| {
                let id = req_str(&payload, "id")?;
                let db = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let deleted = db
                    .lock()
                    .unwrap()
                    .delete_automation(id)
                    .map_err(|e| RpcError::new(e.to_string()))?;
                Ok(json!({ "deleted": deleted }))
            })();
            RpcOutcome::Unary(res)
        }
        "automation.getMemory" => {
            let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
            let content = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.get_automation_memory(id).ok().flatten())
                .unwrap_or_default();
            RpcOutcome::Unary(Ok(json!({ "content": content })))
        }
        "automation.runNow"
        | "automation.cancelRun"
        | "automation.archiveRun"
        | "automation.markRunRead"
        | "automation.resolveProposal" => RpcOutcome::Unary(Ok(json!({ "ok": true }))),

        // --- Flows & Ledger & SAP ---
        "flow.templates" => RpcOutcome::Unary(Ok(json!({ "templates": flow_templates() }))),
        "flow.list" => {
            let runs = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_flow_runs_json().ok())
                .unwrap_or_default();
            RpcOutcome::Unary(Ok(json!({ "runs": runs })))
        }
        "flow.get" => {
            let flow_id = payload.get("flowId").and_then(Value::as_str).unwrap_or("");
            let found = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_flow_runs_json().ok()?.into_iter().find(|r| r["id"] == flow_id));
            match found {
                Some(r) => RpcOutcome::Unary(Ok(r)),
                None => RpcOutcome::Unary(Err(RpcError::new(format!("Flow not found: {flow_id}")))),
            }
        }
        "flow.start" => {
            let res = (|| {
                let project_id = req_str(&payload, "projectId")?;
                if let Some(ms) = payload.get("defaultModelSelection").or_else(|| payload.get("modelSelection")) {
                    validate_effort_value(ms, "Flow")?;
                } else {
                    return Err(RpcError::new("Flow: Select a model and reasoning effort."));
                }
                let flow_id = format!("flow-{}", Uuid::new_v4());
                let now = Utc::now().to_rfc3339();
                let record = json!({
                    "id": flow_id,
                    "projectId": project_id,
                    "status": "running",
                    "revision": 1,
                    "createdAt": now,
                    "updatedAt": now,
                });
                if let Some(db) = &state.db {
                    let guard = db.lock().unwrap();
                    let _ = guard.upsert_flow_run(&flow_id, project_id, "running", 1, &record.to_string());
                    let _ = guard.append_ledger_event("flow.started", "system", Some(&flow_id), None, &record.to_string());
                }
                Ok(record)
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
                    return Err(RpcError::new("SchemaError: Expected \"flow-v1\" at [\"version\"]"));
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
                    .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
                    .collect();
                let rel = format!("flows/{}.yaml", slug.trim_matches('-'));
                let full = Path::new(root).join(&rel);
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
            let flow_id = payload.get("flowId").or_else(|| payload.get("id")).and_then(Value::as_str);
            let action = payload.get("action").and_then(Value::as_str).unwrap_or("cancel");
            let next_status = match action {
                "pause" => "paused",
                "resume" => "running",
                _ => "cancelled",
            };
            if let (Some(db), Some(fid)) = (&state.db, flow_id) {
                let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                let _ = db.lock().unwrap().update_flow_run_status(fid, next_status, &now);
            }
            RpcOutcome::Unary(Ok(json!({ "ok": true, "status": next_status })))
        }
        "flow.killAll" => {
            let mut killed = 0usize;
            if let Some(db) = &state.db {
                let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                if let Ok(n) = db.lock().unwrap().kill_all_flow_runs(&now) {
                    killed = n;
                }
            }
            RpcOutcome::Unary(Ok(json!({ "ok": true, "killed": killed })))
        }

        "ledger.verify" => {
            let (intact, count) = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.verify_ledger().ok())
                .unwrap_or((true, 0));
            RpcOutcome::Unary(Ok(json!({ "intact": intact, "checkedEvents": count })))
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
        "ledger.export" => RpcOutcome::Unary(Ok(json!({ "jsonl": "" }))),
        "ledger.handle" => RpcOutcome::Unary(Ok(json!({ "lines": [] }))),

        "sap.list" => {
            let flow_id = payload.get("flowId").and_then(Value::as_str).unwrap_or("");
            let messages = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_sap_messages(flow_id).ok())
                .unwrap_or_default();
            RpcOutcome::Unary(Ok(json!({ "messages": messages })))
        }

        // --- Cyber Security ---
        "cyberSecurity.status" => {
            let project_id = payload.get("projectId").and_then(Value::as_str).unwrap_or("");
            let (mut assessment, findings) = state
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
            if let Some(a) = assessment.as_mut().and_then(Value::as_object_mut) {
                let mut critical = 0u64;
                let mut high = 0u64;
                let mut medium = 0u64;
                let mut low = 0u64;
                for f in &findings {
                    match f["severity"].as_str() {
                        Some("critical") => critical += 1,
                        Some("high") => high += 1,
                        Some("medium") => medium += 1,
                        _ => low += 1,
                    }
                }
                a.insert(
                    "counts".to_string(),
                    json!({ "critical": critical, "high": high, "medium": medium, "low": low }),
                );
            }
            RpcOutcome::Unary(Ok(json!({
                "assessment": assessment,
                "findings": findings,
                "scanners": [],
            })))
        }
        "cyberSecurity.start" => {
            let res: Result<Value, RpcError> = async {
                let project_id = req_str(&payload, "projectId")?.to_string();
                let ms = payload
                    .get("modelSelection")
                    .ok_or_else(|| RpcError::new("Cyber Security: Select a model and reasoning effort."))?;
                validate_effort_value(ms, "Cyber Security")?;
                let assessment_id = format!("csa-{}", Uuid::new_v4());
                let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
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

                // Run filesystem walk completely outside the SQLite mutex on a blocking thread.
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

                let findings_count = scanned.len();
                let verdict = if findings_count > 0 { "fail" } else { "pass" };
                if let Some(db_mutex) = &state.db {
                    let db = db_mutex.lock().unwrap();
                    for (title, sev, cat, rel, line, desc, rem) in &scanned {
                        let _ = db.insert_cyber_finding(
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
                    let _ = db.insert_cyber_assessment(
                        &assessment_id,
                        &project_id,
                        verdict,
                        &threshold,
                        "{}",
                        "[\"secrets\",\"env\"]",
                    );
                }
                Ok(json!({
                    "assessmentId": assessment_id,
                    "projectId": project_id,
                    "verdict": verdict,
                    "findingsCount": findings_count,
                    "startedAt": now,
                    "finishedAt": now,
                }))
            }
            .await;
            RpcOutcome::Unary(res)
        }
        "cyberSecurity.setFindingStatus" => {
            let finding_id = payload.get("findingId").or_else(|| payload.get("id")).and_then(Value::as_str);
            let status = payload.get("status").and_then(Value::as_str).unwrap_or("resolved");
            if let (Some(db), Some(fid)) = (&state.db, finding_id) {
                let _ = db.lock().unwrap().update_cyber_security_finding_status(fid, status);
            }
            RpcOutcome::Unary(Ok(json!({ "ok": true, "status": status })))
        }

        // --- Project Agents / Hubs ---
        "projectAgent.listSummaries" => {
            let summaries = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_project_agent_summaries().ok())
                .unwrap_or_default();
            RpcOutcome::Unary(Ok(json!({ "summaries": summaries })))
        }
        "projectAgent.configure" => {
            let res = (|| {
                let project_id = req_str(&payload, "projectId")?;
                let db_mutex = state.db.as_ref().ok_or_else(|| RpcError::new("DB unavailable"))?;
                let db = db_mutex.lock().unwrap();
                let project = db
                    .get_project_json(project_id)
                    .ok()
                    .flatten()
                    .ok_or_else(|| RpcError::new(format!("Project \"{project_id}\" was not found.")))?;
                if project["kind"].as_str() != Some("group") {
                    return Err(RpcError::new("The coordinator is only available on hubs."));
                }
                let coord_ms = payload
                    .get("coordinatorModelSelection")
                    .ok_or_else(|| RpcError::new("Coordinator: Select a coordinator model and effort."))?;
                validate_effort_value(coord_ms, "Coordinator")?;
                if let Some(worker_ms) = payload.pointer("/workerRouting/modelSelection") {
                    validate_effort_value(worker_ms, "Thread default")?;
                }
                let coord_name = payload
                    .get("coordinatorName")
                    .and_then(Value::as_str)
                    .or_else(|| project["title"].as_str())
                    .unwrap_or("Coordinator");
                let coord_thread_id = format!("coord-{project_id}");
                let worker_routing_json = payload.get("workerRouting").map(Value::to_string);
                let goal = payload.get("goal").and_then(Value::as_str);
                let revision = db
                    .upsert_project_agent_config(
                        project_id,
                        &coord_thread_id,
                        coord_name,
                        &coord_ms.to_string(),
                        worker_routing_json.as_deref(),
                        goal,
                    )
                    .map_err(|e| RpcError::new(e.to_string()))?;
                let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                Ok(json!({
                    "projectId": project_id,
                    "coordinatorThreadId": coord_thread_id,
                    "coordinatorName": coord_name,
                    "coordinatorModelSelection": coord_ms,
                    "revision": revision,
                    "updatedAt": now,
                }))
            })();
            RpcOutcome::Unary(res)
        }
        "projectAgent.getOverview" => {
            let project_id = payload.get("projectId").and_then(Value::as_str).unwrap_or("");
            let config = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.get_project_agent_config(project_id).ok().flatten());
            let configured = config.is_some();
            let coordinator_status = if configured { "idle" } else { "unconfigured" };
            RpcOutcome::Unary(Ok(json!({
                "projectId": project_id,
                "configured": configured,
                "config": config,
                "linkedProjectIds": [],
                "goal": Value::Null,
                "digest": Value::Null,
                "blockers": [],
                "recentOutcomes": [],
                "coordinatorStatus": coordinator_status,
                "workers": [],
                "hubWorkItems": [],
            })))
        }
        "projectAgent.delete" => {
            let project_id = payload.get("projectId").and_then(Value::as_str).unwrap_or("");
            let deleted = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.delete_project_agent_config(project_id).ok())
                .unwrap_or(false);
            RpcOutcome::Unary(Ok(json!({ "ok": true, "deleted": deleted })))
        }
        "projectAgent.listTasks" => RpcOutcome::Unary(Ok(json!({ "tasks": [], "nextCursor": Value::Null }))),
        "projectAgent.listDocuments" => RpcOutcome::Unary(Ok(json!({ "documents": [] }))),
        "projectAgent.listActivity" => RpcOutcome::Unary(Ok(json!({ "activity": [], "nextCursor": Value::Null }))),
        "projectAgent.listEvidence" => RpcOutcome::Unary(Ok(json!({ "evidence": [] }))),
        "projectAgent.listThreadIndex" => RpcOutcome::Unary(Ok(json!({ "threads": [] }))),
        "projectAgent.library.list" => RpcOutcome::Unary(Ok(json!({ "entries": [] }))),
        m if m.starts_with("projectAgent.") => RpcOutcome::Unary(Ok(json!({ "ok": true }))),

        other => RpcOutcome::Unary(Err(RpcError::with_code(
            format!("Unsupported feature RPC: {other}"),
            "METHOD_NOT_FOUND",
        ))),
    }
}
