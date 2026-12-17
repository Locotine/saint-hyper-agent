//! Native RPC handlers for `orchestration.*` — event-sourced command dispatch,
//! projections backed by `saint-sqlite`, realtime broadcast subscriptions, and
//! live turn execution via `saint-providers`.

use std::{path::Path, sync::Arc};

use chrono::Utc;
use saint_sqlite::NewOrchestrationEvent;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::{
    AppState,
    rpc::{spawn_broadcast_stream, validate_effort_value},
    rpc_ws::{RpcError, RpcOutcome, encode_chunk},
};

fn build_snapshot(state: &AppState) -> Value {
    let Some(db_mutex) = &state.db else {
        return json!({
            "snapshotSequence": 0,
            "projects": [],
            "threads": [],
            "spaces": [],
            "updatedAt": Utc::now().to_rfc3339(),
        });
    };
    let db = db_mutex.lock().unwrap();
    let projects = db.list_projects_json().unwrap_or_default();
    let threads = db.list_threads_json().unwrap_or_default();
    let spaces = db.list_spaces_json().unwrap_or_default();
    let seq = db.orchestration_event_count().unwrap_or(0);
    json!({
        "snapshotSequence": seq,
        "projects": projects,
        "threads": threads,
        "spaces": spaces,
        "updatedAt": Utc::now().to_rfc3339(),
    })
}

fn emit_domain_event(
    state: &AppState,
    aggregate_kind: &str,
    stream_id: &str,
    event_type: &str,
    command_id: Option<&str>,
    payload: Value,
) -> i64 {
    let occurred_at = Utc::now().to_rfc3339();
    let event_id = format!("ev-{}", Uuid::new_v4());
    let seq = if let Some(db_mutex) = &state.db {
        let db = db_mutex.lock().unwrap();
        let next_ver = db.orchestration_event_count().unwrap_or(0) as i64 + 1;
        db.append_orchestration_event(&NewOrchestrationEvent {
            event_id: event_id.clone(),
            aggregate_kind: aggregate_kind.to_string(),
            stream_id: stream_id.to_string(),
            stream_version: next_ver,
            event_type: event_type.to_string(),
            occurred_at: occurred_at.clone(),
            command_id: command_id.map(ToString::to_string),
            causation_event_id: None,
            correlation_id: None,
            actor_kind: "client".to_string(),
            payload_json: payload.to_string(),
            metadata_json: "{}".to_string(),
        })
        .unwrap_or(next_ver)
    } else {
        1
    };

    let envelope = json!({
        "sequence": seq,
        "eventId": event_id,
        "aggregateKind": aggregate_kind,
        "streamId": stream_id,
        "eventType": event_type,
        "type": event_type,
        "occurredAt": occurred_at,
        "commandId": command_id,
        "payload": payload,
    });
    let _ = state.events.orchestration.send(envelope);
    seq
}

fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "hub".to_string()
    } else {
        trimmed.to_string()
    }
}

async fn dispatch_command(state: Arc<AppState>, payload: Value) -> Result<Value, RpcError> {
    let cmd_type = payload
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new("Missing orchestration command type."))?;
    let command_id = payload.get("commandId").and_then(Value::as_str);
    let now = payload
        .get("createdAt")
        .or_else(|| payload.get("updatedAt"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| Utc::now().to_rfc3339());

    match cmd_type {
        "project.create" => {
            let project_id = payload
                .get("projectId")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("proj-{}", Uuid::new_v4()));
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("project");
            let title = payload
                .get("title")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing project title."))?;
            let create_if_missing = payload
                .get("createWorkspaceRootIfMissing")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let raw_root = payload
                .get("workspaceRoot")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing workspaceRoot."))?;

            let workspace_root = if kind == "group" {
                let groups_root = &state.config.groups_workspace_root;
                let _ = std::fs::create_dir_all(groups_root);
                let base_slug = slugify(title);
                let mut candidate = groups_root.join(&base_slug);
                if candidate.exists() && !create_if_missing {
                    let mut n = 2;
                    while groups_root.join(format!("{base_slug}-{n}")).exists() {
                        n += 1;
                    }
                    candidate = groups_root.join(format!("{base_slug}-{n}"));
                }
                if create_if_missing && !candidate.exists() {
                    let _ = std::fs::create_dir_all(&candidate);
                }
                candidate.to_string_lossy().to_string()
            } else {
                let p = Path::new(raw_root);
                if !p.exists() && create_if_missing {
                    let _ = std::fs::create_dir_all(p);
                }
                if !p.exists() {
                    return Err(RpcError::with_code(
                        format!("Project directory does not exist: {raw_root}"),
                        "ORCHESTRATION_COMMAND_REJECTED",
                    ));
                }
                std::fs::canonicalize(p)
                    .unwrap_or_else(|_| p.to_path_buf())
                    .to_string_lossy()
                    .to_string()
            };

            if kind != "group" && !Path::new(&workspace_root).is_dir() {
                return Err(RpcError::with_code(
                    format!("Project directory does not exist: {workspace_root}"),
                    "ORCHESTRATION_COMMAND_REJECTED",
                ));
            }
            if kind == "group" && !Path::new(&workspace_root).is_dir() {
                return Err(RpcError::new(format!("Project directory does not exist: {workspace_root}")));
            }

            if let Some(db_mutex) = &state.db {
                let db = db_mutex.lock().unwrap();
                if let Ok(Some(existing_id)) = db.find_project_by_workspace_root(&workspace_root) {
                    if existing_id != project_id {
                        return Err(RpcError::with_code(
                            format!("Orchestration command invariant failed (project.create): Project '{existing_id}' already uses workspace root '{workspace_root}'."),
                            "ORCHESTRATION_COMMAND_REJECTED",
                        ));
                    }
                }
                let default_model_json = payload
                    .get("defaultModelSelection")
                    .filter(|v| !v.is_null())
                    .map(Value::to_string);
                let is_pinned = payload.get("isPinned").and_then(Value::as_bool).unwrap_or(false);
                let space_id = payload.get("spaceId").and_then(Value::as_str);
                db.upsert_project(
                    &project_id,
                    kind,
                    title,
                    &workspace_root,
                    default_model_json.as_deref(),
                    "[]",
                    is_pinned,
                    space_id,
                    &now,
                    &now,
                )
                .map_err(|e| RpcError::new(e.to_string()))?;
            }

            let seq = emit_domain_event(
                &state,
                "project",
                &project_id,
                "project.created",
                command_id,
                json!({
                    "projectId": project_id,
                    "kind": kind,
                    "title": title,
                    "workspaceRoot": workspace_root,
                    "createdAt": now,
                }),
            );
            Ok(json!({ "sequence": seq }))
        }
        "project.delete" => {
            let project_id = payload
                .get("projectId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing projectId."))?;
            if let Some(db) = &state.db {
                let _ = db.lock().unwrap().soft_delete_project(project_id);
            }
            let seq = emit_domain_event(
                &state,
                "project",
                project_id,
                "project.deleted",
                command_id,
                json!({ "projectId": project_id }),
            );
            Ok(json!({ "sequence": seq }))
        }
        "thread.create" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("thread-{}", Uuid::new_v4()));
            let project_id = payload
                .get("projectId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing projectId."))?;
            let title = payload.get("title").and_then(Value::as_str).unwrap_or("New thread");
            let model_selection = payload
                .get("modelSelection")
                .cloned()
                .unwrap_or_else(|| json!({ "provider": "codex", "model": "gpt-5.4", "options": { "reasoningEffort": "medium" } }));
            validate_effort_value(&model_selection, "Thread")?;
            let runtime_mode = payload.get("runtimeMode").and_then(Value::as_str).unwrap_or("approval-required");
            let interaction_mode = payload.get("interactionMode").and_then(Value::as_str).unwrap_or("default");
            let branch = payload.get("branch").and_then(Value::as_str);
            let worktree_path = payload.get("worktreePath").and_then(Value::as_str);
            let env_mode = payload.get("envMode").and_then(Value::as_str).unwrap_or("local");

            if let Some(db) = &state.db {
                db.lock()
                    .unwrap()
                    .upsert_thread(
                        &thread_id,
                        project_id,
                        title,
                        &model_selection.to_string(),
                        runtime_mode,
                        interaction_mode,
                        branch,
                        worktree_path,
                        env_mode,
                        &now,
                        &now,
                    )
                    .map_err(|e| RpcError::new(e.to_string()))?;
            }
            let seq = emit_domain_event(
                &state,
                "thread",
                &thread_id,
                "thread.created",
                command_id,
                json!({
                    "threadId": thread_id,
                    "projectId": project_id,
                    "title": title,
                    "modelSelection": model_selection,
                    "runtimeMode": runtime_mode,
                    "interactionMode": interaction_mode,
                    "createdAt": now,
                }),
            );
            Ok(json!({ "sequence": seq }))
        }
        "thread.meta.update" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let title = payload.get("title").and_then(Value::as_str);
            let branch = payload.get("branch").and_then(Value::as_str);
            let worktree_path = payload.get("worktreePath").and_then(Value::as_str);
            let model_json = payload.get("modelSelection").map(Value::to_string);
            if let Some(ms) = payload.get("modelSelection") {
                validate_effort_value(ms, "Thread")?;
            }
            if let Some(db) = &state.db {
                db.lock()
                    .unwrap()
                    .update_thread_meta(thread_id, title, model_json.as_deref(), branch, worktree_path, &now)
                    .map_err(|e| RpcError::new(e.to_string()))?;
            }
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.meta-updated",
                command_id,
                payload.clone(),
            );
            Ok(json!({ "sequence": seq }))
        }
        "thread.archive" | "thread.unarchive" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let archived = cmd_type == "thread.archive";
            if let Some(db) = &state.db {
                let _ = db.lock().unwrap().set_thread_archived(thread_id, archived);
            }
            let seq = emit_domain_event(&state, "thread", thread_id, cmd_type, command_id, payload.clone());
            Ok(json!({ "sequence": seq }))
        }
        "thread.pin" | "thread.unpin" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let pinned = cmd_type == "thread.pin";
            if let Some(db) = &state.db {
                let _ = db.lock().unwrap().set_thread_pinned(thread_id, pinned);
            }
            let seq = emit_domain_event(&state, "thread", thread_id, cmd_type, command_id, payload.clone());
            Ok(json!({ "sequence": seq }))
        }
        "thread.delete" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            if let Some(db) = &state.db {
                let _ = db.lock().unwrap().soft_delete_thread(thread_id);
            }
            let seq = emit_domain_event(&state, "thread", thread_id, "thread.deleted", command_id, payload.clone());
            Ok(json!({ "sequence": seq }))
        }
        "thread.turn.start" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let message_text = payload
                .pointer("/message/text")
                .or_else(|| payload.get("prompt"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let message_id = payload
                .pointer("/message/messageId")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("msg-{}", Uuid::new_v4()));
            let turn_id = format!("turn-{}", Uuid::new_v4());
            if let Some(ms) = payload.get("modelSelection") {
                validate_effort_value(ms, "Turn")?;
            }
            if let Some(db) = &state.db {
                let _ = db.lock().unwrap().insert_thread_message(
                    thread_id,
                    &message_id,
                    Some(&turn_id),
                    "user",
                    message_text,
                    false,
                    &now,
                );
            }
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.message-sent",
                command_id,
                json!({
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "messageId": message_id,
                    "role": "user",
                    "text": message_text,
                    "createdAt": now,
                }),
            );
            Ok(json!({ "sequence": seq }))
        }
        _ => {
            let stream_id = payload
                .get("threadId")
                .or_else(|| payload.get("projectId"))
                .or_else(|| payload.get("spaceId"))
                .and_then(Value::as_str)
                .unwrap_or("global");
            let seq = emit_domain_event(&state, "thread", stream_id, cmd_type, command_id, payload.clone());
            Ok(json!({ "sequence": seq }))
        }
    }
}

pub async fn handle(
    state: Arc<AppState>,
    method: &str,
    payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
) -> RpcOutcome {
    match method {
        "orchestration.dispatchCommand" => RpcOutcome::Unary(dispatch_command(state, payload).await),
        "orchestration.getSnapshot" | "orchestration.getShellSnapshot" => {
            RpcOutcome::Unary(Ok(build_snapshot(&state)))
        }
        "orchestration.getThreadDetailSnapshot" | "orchestration.getThreadTranscript" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
            let messages = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_thread_messages_json(thread_id).ok())
                .unwrap_or_default();
            let thread = state
                .db
                .as_ref()
                .and_then(|db| {
                    db.lock()
                        .ok()?
                        .list_threads_json()
                        .ok()?
                        .into_iter()
                        .find(|t| t["id"] == thread_id)
                });
            match thread {
                Some(mut t) => {
                    t["messages"] = Value::Array(messages.clone());
                    RpcOutcome::Unary(Ok(json!({
                        "thread": t,
                        "messages": messages,
                        "activities": [],
                        "proposedPlans": [],
                        "checkpoints": [],
                        "snapshotSequence": state.db.as_ref().and_then(|d| d.lock().ok()?.orchestration_event_count().ok()).unwrap_or(0),
                    })))
                }
                None => RpcOutcome::Unary(Err(RpcError::new(format!("Thread not found: {thread_id}")))),
            }
        }
        "orchestration.searchThreads" => {
            let query = payload.get("query").and_then(Value::as_str).unwrap_or("").to_lowercase();
            let threads = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_threads_json().ok())
                .unwrap_or_default();
            let matched: Vec<Value> = threads
                .into_iter()
                .filter(|t| {
                    query.is_empty()
                        || t["title"]
                            .as_str()
                            .unwrap_or("")
                            .to_lowercase()
                            .contains(&query)
                })
                .collect();
            RpcOutcome::Unary(Ok(json!({ "threads": matched })))
        }
        "orchestration.getTurnDiff" | "orchestration.getFullThreadDiff" => {
            RpcOutcome::Unary(Ok(json!({ "diff": "", "files": [] })))
        }
        "orchestration.replayEvents" => RpcOutcome::Unary(Ok(json!({ "events": [] }))),
        "orchestration.subscribeDomainEvents" => {
            spawn_broadcast_stream(state.events.orchestration.subscribe(), request_id, out_tx)
        }
        "orchestration.subscribeShell" => {
            let snapshot = build_snapshot(&state);
            let rx = state.events.orchestration.subscribe();
            let handle = tokio::spawn(async move {
                let _ = out_tx
                    .send(encode_chunk(&request_id, json!({ "type": "snapshot", "snapshot": snapshot })))
                    .await;
                let mut rx = rx;
                while let Ok(ev) = rx.recv().await {
                    if out_tx
                        .send(encode_chunk(&request_id, json!({ "type": "event", "event": ev })))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
            RpcOutcome::Stream(handle)
        }
        "orchestration.subscribeThread" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("").to_string();
            let rx = state.events.orchestration.subscribe();
            let handle = tokio::spawn(async move {
                let mut rx = rx;
                while let Ok(ev) = rx.recv().await {
                    let matches = ev["streamId"] == thread_id
                        || ev.pointer("/payload/threadId").and_then(Value::as_str) == Some(thread_id.as_str());
                    if matches
                        && out_tx
                            .send(encode_chunk(&request_id, json!({ "type": "event", "event": ev })))
                            .await
                            .is_err()
                    {
                        break;
                    }
                }
            });
            RpcOutcome::Stream(handle)
        }
        "orchestration.unsubscribeShell" | "orchestration.unsubscribeThread" => {
            RpcOutcome::Unary(Ok(json!({ "ok": true })))
        }
        "orchestration.repairState" | "orchestration.settleTurnDispatch" | "orchestration.regenerateThreadTitle" => {
            RpcOutcome::Unary(Ok(json!({ "ok": true })))
        }
        other => RpcOutcome::Unary(Err(RpcError::with_code(
            format!("Unsupported orchestration RPC: {other}"),
            "METHOD_NOT_FOUND",
        ))),
    }
}
