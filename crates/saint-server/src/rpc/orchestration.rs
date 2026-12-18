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
    let next_ver = state
        .event_seq
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        + 1;
    let seq = if let Some(db_mutex) = &state.db {
        let db = db_mutex.lock().unwrap();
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
        next_ver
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

fn build_thread_detail_snapshot(state: &AppState, thread_id: &str) -> Option<Value> {
    let db = state.db.as_ref()?.lock().ok()?;
    let mut thread = db.get_thread_json(thread_id).ok()??;
    let messages = db.list_thread_messages_json(thread_id).unwrap_or_default();
    let snapshot_seq = state.event_seq.load(std::sync::atomic::Ordering::Relaxed);
    if let Some(obj) = thread.as_object_mut() {
        obj.insert("messages".to_string(), Value::Array(messages.clone()));
        obj.entry("proposedPlans".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        obj.entry("activities".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        obj.entry("checkpoints".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        obj.entry("session".to_string()).or_insert(Value::Null);
        obj.entry("latestTurn".to_string()).or_insert(Value::Null);
        obj.entry("handoff".to_string()).or_insert(Value::Null);
        obj.entry("deletedAt".to_string()).or_insert(Value::Null);
    }
    Some(json!({
        "snapshotSequence": snapshot_seq,
        "thread": thread,
        "messages": messages,
    }))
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
                let _ = std::fs::create_dir_all(&candidate);
                normalize_display_path(&std::fs::canonicalize(&candidate).unwrap_or(candidate))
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
                normalize_display_path(&std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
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

            // Spawn real local provider CLI execution in the background when available.
            if !message_text.trim().is_empty() {
                let provider = payload
                    .pointer("/modelSelection/provider")
                    .and_then(Value::as_str)
                    .unwrap_or("claudeAgent")
                    .to_string();
                let model = payload
                    .pointer("/modelSelection/model")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let cwd = state.db.as_ref().and_then(|db| {
                    let guard = db.lock().ok()?;
                    let threads = guard.list_threads_json().ok()?;
                    let project_id = threads
                        .into_iter()
                        .find(|t| t["id"] == thread_id)
                        .and_then(|t| t["projectId"].as_str().map(ToString::to_string))?;
                    let projects = guard.list_projects_json().ok()?;
                    projects
                        .into_iter()
                        .find(|p| p["id"] == project_id)
                        .and_then(|p| p["workspaceRoot"].as_str().map(ToString::to_string))
                });
                let req = LiveTurnRequest {
                    state: state.clone(),
                    thread_id: thread_id.to_string(),
                    turn_id: turn_id.clone(),
                    command_id: command_id.map(ToString::to_string),
                    provider,
                    model,
                    prompt: message_text.to_string(),
                    cwd,
                };
                tokio::spawn(async move {
                    run_live_provider_turn(req).await;
                });
            }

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
            match build_thread_detail_snapshot(&state, thread_id) {
                Some(snap) => RpcOutcome::Unary(Ok(snap)),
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
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let from_turn = payload.get("fromTurnCount").and_then(Value::as_u64).unwrap_or(0);
            let to_turn = payload.get("toTurnCount").and_then(Value::as_u64).unwrap_or(0);
            let cwd = state.db.as_ref().and_then(|db| {
                let db = db.lock().ok()?;
                let thread = db.get_thread_json(&thread_id).ok().flatten()?;
                if let Some(wt) = thread["worktreePath"].as_str().filter(|s| !s.is_empty()) {
                    return Some(wt.to_string());
                }
                let pid = thread["projectId"].as_str()?;
                let projects = db.list_projects().ok()?;
                projects
                    .into_iter()
                    .find(|p| p.project_id == pid)
                    .map(|p| p.workspace_root)
            });
            let (diff, files) = if let Some(cwd_str) = cwd {
                tokio::task::spawn_blocking(move || {
                    let cwd_path = std::path::Path::new(&cwd_str);
                    let diff = saint_git::git_read_working_tree_diff(cwd_path).unwrap_or_default();
                    let status = saint_git::git_status(cwd_path).ok();
                    let files: Vec<Value> = status
                        .map(|s| {
                            s.entries
                                .into_iter()
                                .map(|e| json!({ "path": e.path, "status": e.status }))
                                .collect()
                        })
                        .unwrap_or_default();
                    (diff, files)
                })
                .await
                .unwrap_or_default()
            } else {
                (String::new(), Vec::new())
            };
            RpcOutcome::Unary(Ok(json!({
                "threadId": thread_id,
                "fromTurnCount": from_turn,
                "toTurnCount": to_turn,
                "diff": diff,
                "files": files,
            })))
        }
        "orchestration.replayEvents" => {
            let from_seq = payload
                .get("fromSequenceExclusive")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let limit = payload
                .get("limit")
                .and_then(Value::as_i64)
                .unwrap_or(500)
                .clamp(1, 5000);
            let rows = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_orchestration_events_after(from_seq, limit).ok())
                .unwrap_or_default();
            let events: Vec<Value> = rows
                .into_iter()
                .map(|r| {
                    json!({
                        "sequence": r.sequence,
                        "eventId": r.event_id,
                        "aggregateKind": r.aggregate_kind,
                        "streamId": r.stream_id,
                        "streamVersion": r.stream_version,
                        "type": r.event_type,
                        "occurredAt": r.occurred_at,
                        "commandId": r.command_id,
                        "causationEventId": r.causation_event_id,
                        "correlationId": r.correlation_id,
                        "actorKind": r.actor_kind,
                        "payload": serde_json::from_str::<Value>(&r.payload_json).unwrap_or_else(|_| json!({})),
                        "metadata": serde_json::from_str::<Value>(&r.metadata_json).unwrap_or_else(|_| json!({})),
                    })
                })
                .collect();
            RpcOutcome::Unary(Ok(json!({ "events": events })))
        }
        "orchestration.subscribeDomainEvents" => {
            spawn_broadcast_stream(state.events.orchestration.subscribe(), request_id, out_tx)
        }
        "orchestration.subscribeShell" => {
            let snapshot = build_snapshot(&state);
            let rx = state.events.orchestration.subscribe();
            let handle = tokio::spawn(async move {
                let _ = out_tx
                    .send(encode_chunk(&request_id, json!({ "kind": "snapshot", "snapshot": snapshot })))
                    .await;
                let mut rx = rx;
                while let Ok(_ev) = rx.recv().await {
                    // Domain events are streamed via orchestration.subscribeDomainEvents;
                    // shell-level updates use OrchestrationShellStreamEvent `kind` variants.
                }
            });
            RpcOutcome::Stream(handle)
        }
        "orchestration.subscribeThread" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("").to_string();
            let rx = state.events.orchestration.subscribe();
            let sub_state = state.clone();
            let handle = tokio::spawn(async move {
                if let Some(snap) = build_thread_detail_snapshot(&sub_state, &thread_id) {
                    if out_tx
                        .send(encode_chunk(
                            &request_id,
                            json!({ "kind": "snapshot", "snapshot": snap }),
                        ))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                let mut rx = rx;
                while let Ok(ev) = rx.recv().await {
                    let matches = ev["streamId"] == thread_id
                        || ev.pointer("/payload/threadId").and_then(Value::as_str) == Some(thread_id.as_str());
                    if matches {
                        if let Some(snap) = build_thread_detail_snapshot(&sub_state, &thread_id) {
                            if out_tx
                                .send(encode_chunk(
                                    &request_id,
                                    json!({ "kind": "snapshot", "snapshot": snap }),
                                ))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            });
            RpcOutcome::Stream(handle)
        }
        "orchestration.unsubscribeShell" | "orchestration.unsubscribeThread" => {
            RpcOutcome::Unary(Ok(Value::Null))
        }
        "orchestration.listProjectImports" => {
            let providers: Vec<String> = payload
                .get("providers")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let sources: Vec<Value> = providers
                .into_iter()
                .map(|provider| {
                    json!({
                        "provider": provider,
                        "error": Value::Null,
                    })
                })
                .collect();
            RpcOutcome::Unary(Ok(json!({
                "projects": [],
                "sources": sources,
            })))
        }
        "orchestration.listProviderDeliveryBlockers" => {
            RpcOutcome::Unary(Ok(Value::Array(Vec::new())))
        }
        "orchestration.prepareQuitResume" => {
            let requested: Vec<String> = payload
                .get("threadIds")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let existing: std::collections::HashSet<String> = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_threads(None).ok())
                .map(|threads| threads.into_iter().map(|t| t.thread_id).collect())
                .unwrap_or_default();
            let recorded: Vec<String> = requested
                .into_iter()
                .filter(|id| existing.contains(id))
                .collect();
            RpcOutcome::Unary(Ok(json!({
                "recordedThreadIds": recorded,
                "recordedAt": Utc::now().to_rfc3339(),
            })))
        }
        "orchestration.repairState" => {
            if let Some(ref db_path) = state.db_path {
                let replayed = crate::orchestration_routes::replay_snapshot_from_sqlite(db_path);
                let mut guard = state.orchestration.lock().await;
                *guard = replayed;
            }
            RpcOutcome::Unary(Ok(build_snapshot(&state)))
        }
        "orchestration.settleTurnDispatch" | "orchestration.regenerateThreadTitle" => {
            RpcOutcome::Unary(Ok(json!({ "ok": true })))
        }
        other => RpcOutcome::Unary(Err(RpcError::with_code(
            format!("Unsupported orchestration RPC: {other}"),
            "METHOD_NOT_FOUND",
        ))),
    }
}

struct LiveTurnRequest {
    state: Arc<AppState>,
    thread_id: String,
    turn_id: String,
    command_id: Option<String>,
    provider: String,
    model: Option<String>,
    prompt: String,
    cwd: Option<String>,
}

fn normalize_display_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{stripped}");
        }
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return stripped.to_string();
        }
    }
    s.to_string()
}

fn resolve_provider_binary(provider: &str) -> Option<(String, &'static str)> {
    let bin = match provider {
        "claudeAgent" => "claude",
        "codex" => "codex",
        "opencode" => "opencode",
        "cursor" => "cursor",
        "droid" => "droid",
        "devin" => "devin",
        "pi" => "pi",
        "omp" => "omp",
        "grok" => "grok",
        "antigravity" => "antigravity",
        _ => return None,
    };
    #[cfg(windows)]
    let exts: &[&str] = &[".exe", ".cmd", ".bat", ""];
    #[cfg(not(windows))]
    let exts: &[&str] = &[""];

    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(path_var) = std::env::var("PATH") {
        dirs.extend(std::env::split_paths(&path_var));
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        let h = std::path::PathBuf::from(home);
        dirs.push(h.join(".local/bin"));
        dirs.push(h.join(".bun/bin"));
        dirs.push(h.join(".local/share/mise/shims"));
    }
    #[cfg(target_os = "macos")]
    {
        dirs.push(std::path::PathBuf::from("/opt/homebrew/bin"));
        dirs.push(std::path::PathBuf::from("/usr/local/bin"));
    }
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            dirs.push(std::path::PathBuf::from(appdata).join("npm"));
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            dirs.push(std::path::PathBuf::from(local).join("Programs"));
        }
    }
    for dir in dirs {
        for ext in exts {
            let candidate = dir.join(format!("{bin}{ext}"));
            if candidate.is_file() {
                return Some((candidate.to_string_lossy().to_string(), bin));
            }
        }
    }
    None
}

async fn run_live_provider_turn(req: LiveTurnRequest) {
    let Some((bin_path, bin_name)) = resolve_provider_binary(&req.provider) else {
        return;
    };

    let started_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    emit_domain_event(
        &req.state,
        "thread",
        &req.thread_id,
        "thread.turn.started",
        req.command_id.as_deref(),
        json!({
            "threadId": req.thread_id,
            "turnId": req.turn_id,
            "provider": req.provider,
            "startedAt": started_at,
        }),
    );

    let mut cmd = {
        #[cfg(windows)]
        {
            let lower = bin_path.to_ascii_lowercase();
            let mut c = if lower.ends_with(".cmd") || lower.ends_with(".bat") {
                let mut shell = tokio::process::Command::new("cmd");
                shell.args(["/C", &bin_path]);
                shell
            } else {
                tokio::process::Command::new(&bin_path)
            };
            c.creation_flags(0x0800_0000);
            c
        }
        #[cfg(not(windows))]
        {
            tokio::process::Command::new(&bin_path)
        }
    };
    cmd.env_remove("CLAUDECODE");
    cmd.stdin(std::process::Stdio::null());
    if let Some(cwd) = &req.cwd {
        if std::path::Path::new(cwd).is_dir() {
            cmd.current_dir(cwd);
        }
    }

    let existing_claude_session = if bin_name == "claude" {
        req.state
            .claude_sessions
            .lock()
            .ok()
            .and_then(|m| m.get(&req.thread_id).cloned())
    } else {
        None
    };
    match bin_name {
        "claude" => {
            cmd.args(["-p", &req.prompt, "--output-format", "json"]);
            if let Some(ref sid) = existing_claude_session {
                cmd.args(["--resume", sid]);
            }
            if let Some(model) = &req.model {
                if !model.is_empty() && model != "default" && model != "auto" {
                    cmd.args(["--model", model]);
                }
            }
        }
        "codex" => {
            cmd.args(["exec", &req.prompt]);
        }
        "opencode" => {
            cmd.args(["run", &req.prompt]);
        }
        _ => {
            cmd.arg(&req.prompt);
        }
    }

    let output = tokio::time::timeout(std::time::Duration::from_secs(90), cmd.output()).await;
    let (status, text) = match output {
        Ok(Ok(out)) if out.status.success() => {
            let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if bin_name == "claude" {
                if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                    if let Some(sid) = parsed.get("session_id").and_then(Value::as_str) {
                        if !sid.is_empty() {
                            if let Ok(mut map) = req.state.claude_sessions.lock() {
                                map.insert(req.thread_id.clone(), sid.to_string());
                            }
                        }
                    }
                    let reply = parsed
                        .get("result")
                        .and_then(Value::as_str)
                        .unwrap_or(&raw)
                        .trim()
                        .to_string();
                    ("completed", reply)
                } else {
                    ("completed", raw)
                }
            } else {
                ("completed", raw)
            }
        }
        Ok(Ok(out)) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let msg = if !stderr.is_empty() { stderr } else { stdout };
            ("error", format!("Provider exited with error: {msg}"))
        }
        Ok(Err(err)) => ("error", format!("Failed to spawn provider: {err}")),
        Err(_) => ("error", "Provider turn timed out after 90s.".to_string()),
    };

    let completed_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let assistant_msg_id = format!("msg-{}", Uuid::new_v4());
    if !text.is_empty() {
        if let Some(db) = &req.state.db {
            let _ = db.lock().unwrap().insert_thread_message(
                &req.thread_id,
                &assistant_msg_id,
                Some(&req.turn_id),
                "assistant",
                &text,
                false,
                &completed_at,
            );
        }
        emit_domain_event(
            &req.state,
            "thread",
            &req.thread_id,
            "thread.message-sent",
            req.command_id.as_deref(),
            json!({
                "threadId": req.thread_id,
                "turnId": req.turn_id,
                "messageId": assistant_msg_id,
                "role": "assistant",
                "text": text,
                "createdAt": completed_at,
            }),
        );
    }

    emit_domain_event(
        &req.state,
        "thread",
        &req.thread_id,
        "thread.turn.completed",
        req.command_id.as_deref(),
        json!({
            "threadId": req.thread_id,
            "turnId": req.turn_id,
            "status": status,
            "completedAt": completed_at,
        }),
    );
}
