//! Native RPC handlers for `orchestration.*` — event-sourced command dispatch,
//! projections backed by `saint-sqlite`, realtime broadcast subscriptions, and
//! live turn execution via `saint-providers`.

use std::{path::Path, sync::Arc};

use chrono::Utc;
use saint_sqlite::NewOrchestrationEvent;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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
        "aggregateId": stream_id,
        "type": event_type,
        "occurredAt": occurred_at,
        "commandId": command_id,
        "causationEventId": Value::Null,
        "correlationId": Value::Null,
        "metadata": {},
        "payload": payload,
    });
    let _ = state.events.orchestration.send(envelope);
    seq
}

const SEARCH_THREADS_DEFAULT_LIMIT: usize = 20;
const SEARCH_THREADS_MAX_LIMIT: usize = 50;
const SEARCH_THREADS_MAX_EXCERPT_LENGTH: usize = 320;
const SEARCH_EXCERPT_CONTEXT_BEFORE: usize = 80;
const SEARCH_ELLIPSIS: &str = "...";

fn normalize_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Distinct lowercase words of the query; every one must match.
fn tokenize_thread_search_query(query: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    for token in normalize_whitespace(query).to_lowercase().split(' ') {
        if !token.is_empty() && !tokens.iter().any(|t| t == token) {
            tokens.push(token.to_string());
        }
    }
    tokens
}

/// A window around the phrase (or earliest token) so the client can build its own snippet.
fn build_thread_search_excerpt(text: &str, query: &str, tokens: &[String]) -> String {
    let display: Vec<char> = normalize_whitespace(text).chars().collect();
    if display.len() <= SEARCH_THREADS_MAX_EXCERPT_LENGTH {
        return display.into_iter().collect();
    }
    let max_body = SEARCH_THREADS_MAX_EXCERPT_LENGTH - SEARCH_ELLIPSIS.len() * 2;
    let lower: Vec<char> = display.iter().flat_map(|c| c.to_lowercase()).collect();
    let find = |needle: &str| -> Option<usize> {
        let needle: Vec<char> = needle.chars().collect();
        if needle.is_empty() || lower.len() != display.len() {
            return None;
        }
        lower.windows(needle.len()).position(|w| w == needle.as_slice())
    };
    let hit = find(&normalize_whitespace(query).to_lowercase())
        .or_else(|| tokens.iter().filter_map(|t| find(t)).min())
        .unwrap_or(0);
    let start = hit
        .saturating_sub(SEARCH_EXCERPT_CONTEXT_BEFORE)
        .min(display.len().saturating_sub(max_body));
    let end = (start + max_body).min(display.len());
    let body: String = display[start..end].iter().collect();
    format!(
        "{}{}{}",
        if start > 0 { SEARCH_ELLIPSIS } else { "" },
        body.trim(),
        if end < display.len() { SEARCH_ELLIPSIS } else { "" }
    )
}

/// Where the thread's provider session keeps its native transcript, when known.
async fn thread_transcript(state: &Arc<AppState>, thread_id: &str) -> Result<Value, RpcError> {
    let Some(db_mutex) = &state.db else {
        return Err(RpcError::new("Thread transcripts need the Saint database."));
    };
    let binding = {
        let db = db_mutex.lock().map_err(|_| RpcError::new("Saint database is unavailable."))?;
        db.get_provider_session_binding(thread_id)
            .map_err(|error| RpcError::new(format!("Failed to locate the thread transcript: {error}")))?
    };
    let Some((provider, cursor)) = binding else {
        return Ok(json!({ "provider": Value::Null, "transcriptPath": Value::Null }));
    };
    let homes = crate::provider_transcripts::homes_from_settings(&crate::rpc::server_and_provider::load_settings(state));
    let user_home = state.config.home_dir.clone();
    let provider_for_search = provider.clone();
    let path = tokio::task::spawn_blocking(move || {
        crate::provider_transcripts::resolve_provider_transcript_path(&provider_for_search, &cursor, &homes, &user_home)
    })
    .await
    .ok()
    .flatten();
    Ok(json!({
        "provider": provider,
        "transcriptPath": path.map(|p| p.to_string_lossy().into_owned()),
    }))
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

fn record_command_receipt(
    state: &AppState,
    command_id: Option<&str>,
    aggregate_kind: &str,
    aggregate_id: &str,
    sequence: i64,
) {
    let Some(cmd_id) = command_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    if let Some(db) = &state.db {
        if let Ok(guard) = db.lock() {
            let _ = guard.insert_command_receipt(
                cmd_id,
                aggregate_kind,
                aggregate_id,
                sequence,
                "accepted",
                None,
            );
        }
    }
}

pub(crate) async fn dispatch_command(state: Arc<AppState>, payload: Value) -> Result<Value, RpcError> {
    let cmd_type = payload
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new("Missing orchestration command type."))?;
    let command_id = payload
        .get("commandId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(cmd_id) = command_id {
        if let Some(db) = &state.db {
            if let Ok(guard) = db.lock() {
                if let Ok(Some(receipt)) = guard.get_command_receipt(cmd_id) {
                    if receipt.status == "accepted" {
                        return Ok(json!({ "sequence": receipt.result_sequence }));
                    }
                    return Err(RpcError::with_code(
                        receipt
                            .error
                            .unwrap_or_else(|| "Command was previously rejected.".to_string()),
                        "ORCHESTRATION_COMMAND_REJECTED",
                    ));
                }
            }
        }
    }
    let now = payload
        .get("createdAt")
        .or_else(|| payload.get("updatedAt"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true));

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

            let default_model_val = payload
                .get("defaultModelSelection")
                .cloned()
                .unwrap_or(Value::Null);
            let is_pinned = payload.get("isPinned").and_then(Value::as_bool).unwrap_or(false);
            let space_id = payload.get("spaceId").and_then(Value::as_str);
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
                let default_model_json = (!default_model_val.is_null()).then(|| default_model_val.to_string());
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
                    "defaultModelSelection": default_model_val,
                    "scripts": [],
                    "isPinned": is_pinned,
                    "spaceId": space_id,
                    "createdAt": now,
                    "updatedAt": now,
                }),
            );
            record_command_receipt(&state, command_id, "project", &project_id, seq);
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
                json!({ "projectId": project_id, "deletedAt": now }),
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
                    "envMode": env_mode,
                    "branch": branch,
                    "worktreePath": worktree_path,
                    "createdAt": now,
                    "updatedAt": now,
                }),
            );
            record_command_receipt(&state, command_id, "thread", &thread_id, seq);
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
            let mut meta_payload = json!({
                "threadId": thread_id,
                "updatedAt": now,
            });
            if let Some(obj) = meta_payload.as_object_mut() {
                if let Some(t) = title {
                    obj.insert("title".into(), json!(t));
                }
                if let Some(ms) = payload.get("modelSelection") {
                    obj.insert("modelSelection".into(), ms.clone());
                }
                if payload.get("branch").is_some() {
                    obj.insert("branch".into(), json!(branch));
                }
                if payload.get("worktreePath").is_some() {
                    obj.insert("worktreePath".into(), json!(worktree_path));
                }
            }
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.meta-updated",
                command_id,
                meta_payload,
            );
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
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
            let (ev_type, ev_payload) = if archived {
                (
                    "thread.archived",
                    json!({ "threadId": thread_id, "archivedAt": now, "updatedAt": now }),
                )
            } else {
                (
                    "thread.unarchived",
                    json!({ "threadId": thread_id, "unarchivedAt": now, "updatedAt": now }),
                )
            };
            let seq = emit_domain_event(&state, "thread", thread_id, ev_type, command_id, ev_payload);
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
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.meta-updated",
                command_id,
                json!({ "threadId": thread_id, "isPinned": pinned, "updatedAt": now }),
            );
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
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.deleted",
                command_id,
                json!({ "threadId": thread_id, "deletedAt": now }),
            );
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
            record_command_receipt(&state, command_id, "thread", thread_id, seq);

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
            record_command_receipt(&state, command_id, "thread", stream_id, seq);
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
        "orchestration.getThreadDetailSnapshot" => {
            // The contract result is nullable: an unknown or deleted thread is `null`, which
            // lets a client drop a stale route instead of treating it as a failure.
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
            RpcOutcome::Unary(Ok(build_thread_detail_snapshot(&state, thread_id).unwrap_or(Value::Null)))
        }
        "orchestration.getThreadTranscript" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("").to_string();
            RpcOutcome::Unary(thread_transcript(&state, &thread_id).await)
        }
        "orchestration.searchThreads" => {
            let query = payload.get("query").and_then(Value::as_str).unwrap_or("").to_string();
            let limit = payload
                .get("limit")
                .and_then(Value::as_u64)
                .map_or(SEARCH_THREADS_DEFAULT_LIMIT, |l| usize::try_from(l).unwrap_or(usize::MAX))
                .clamp(1, SEARCH_THREADS_MAX_LIMIT);
            let tokens = tokenize_thread_search_query(&query);
            let Some(db_mutex) = &state.db else {
                return RpcOutcome::Unary(Ok(json!({ "matches": [] })));
            };
            let rows = match db_mutex.lock() {
                Ok(db) => db.search_thread_messages(&tokens, limit),
                Err(_) => return RpcOutcome::Unary(Err(RpcError::new("Saint database is unavailable."))),
            };
            match rows {
                Ok(rows) => {
                    let matches: Vec<Value> = rows
                        .into_iter()
                        .map(|(thread_id, body, match_count)| {
                            json!({
                                "threadId": thread_id,
                                "excerpt": build_thread_search_excerpt(&body, &query, &tokens),
                                "matchCount": match_count.max(1),
                            })
                        })
                        .collect();
                    RpcOutcome::Unary(Ok(json!({ "matches": matches })))
                }
                Err(error) => RpcOutcome::Unary(Err(RpcError::new(format!("Failed to search threads: {error}")))),
            }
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
                        "aggregateId": r.stream_id,
                        "type": r.event_type,
                        "occurredAt": r.occurred_at,
                        "commandId": r.command_id,
                        "causationEventId": r.causation_event_id,
                        "correlationId": r.correlation_id,
                        "metadata": serde_json::from_str::<Value>(&r.metadata_json).unwrap_or_else(|_| json!({})),
                        "payload": serde_json::from_str::<Value>(&r.payload_json).unwrap_or_else(|_| json!({})),
                    })
                })
                .collect();
            RpcOutcome::Unary(Ok(Value::Array(events)))
        }
        "orchestration.getInlineVisual" => {
            RpcOutcome::Unary(read_inline_visual(&state, &payload))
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
        "orchestration.settleTurnDispatch" => {
            RpcOutcome::Unary(handle_settle_turn_dispatch(&state, &payload))
        }
        "orchestration.regenerateThreadTitle" => {
            RpcOutcome::Unary(handle_regenerate_thread_title(&state, &payload))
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

fn is_inline_visual_id(value: &str) -> bool {
    let Some(hex_part) = value.strip_prefix("vis_") else {
        return false;
    };
    hex_part.len() == 32
        && hex_part
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn read_inline_visual(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::with_code("threadId is required", "INVALID_INPUT"))?;
    let visual_id = payload
        .get("visualId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| is_inline_visual_id(s))
        .ok_or_else(|| RpcError::with_code("visualId must match vis_<32-hex>", "INVALID_INPUT"))?;
    let mut hasher = Sha256::new();
    hasher.update(thread_id.as_bytes());
    let thread_hash = hex::encode(hasher.finalize());
    let path = state
        .config
        .attachments_dir
        .join("visuals")
        .join(thread_hash)
        .join(format!("{visual_id}.html"));
    let html = std::fs::read_to_string(&path).map_err(|_| {
        RpcError::with_code(
            format!("Inline visual '{visual_id}' was not found."),
            "inline-visual-missing",
        )
    })?;
    Ok(json!({
        "visualId": visual_id,
        "html": html,
    }))
}

fn handle_settle_turn_dispatch(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let command = payload
        .get("command")
        .filter(|v| v.is_object())
        .ok_or_else(|| RpcError::with_code("command object is required", "INVALID_INPUT"))?;
    let cmd_type = command.get("type").and_then(Value::as_str).unwrap_or("");
    if cmd_type != "thread.turn.start" {
        return Err(RpcError::with_code(
            "settleTurnDispatch only settles thread.turn.start commands.",
            "INVALID_INPUT",
        ));
    }
    let command_id = command
        .get("commandId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::with_code("command.commandId is required", "INVALID_INPUT"))?;
    let thread_id = command
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::with_code("command.threadId is required", "INVALID_INPUT"))?;

    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let guard = db
        .lock()
        .map_err(|_| RpcError::new("Database lock poisoned"))?;
    if let Some(receipt) = guard
        .get_command_receipt(command_id)
        .map_err(|e| RpcError::new(e.to_string()))?
    {
        if receipt.status == "accepted" {
            return Ok(json!({
                "status": "accepted",
                "sequence": receipt.result_sequence.max(0),
            }));
        }
        return Ok(json!({
            "status": "rejected",
            "message": receipt
                .error
                .unwrap_or_else(|| "Turn dispatch was previously rejected.".to_string()),
        }));
    }

    let message = "Turn dispatch was not accepted before disconnect.";
    guard
        .insert_command_receipt(command_id, "thread", thread_id, 0, "rejected", Some(message))
        .map_err(|e| RpcError::new(e.to_string()))?;
    Ok(json!({
        "status": "rejected",
        "message": message,
    }))
}

fn derive_thread_title_from_text(raw: &str) -> Option<String> {
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let cleaned = first_line
        .trim_start_matches(['#', '>', '-', '*', '`'])
        .trim();
    let normalized = normalize_whitespace(cleaned);
    if normalized.is_empty() {
        return None;
    }
    let mut chars: Vec<char> = normalized.chars().collect();
    if chars.len() > 72 {
        chars.truncate(72);
        while chars.last().is_some_and(|c| !c.is_whitespace()) && chars.len() > 24 {
            chars.pop();
        }
    }
    let candidate: String = chars.into_iter().collect();
    let final_title = candidate.trim().trim_end_matches(['.', ':', ';', ',']).trim();
    (!final_title.is_empty()).then(|| final_title.to_string())
}

fn handle_regenerate_thread_title(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::with_code("threadId is required", "INVALID_INPUT"))?;
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let (current_title, before_seq, context_text) = {
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        let thread = guard
            .get_thread_json(thread_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .ok_or_else(|| {
                RpcError::with_code(format!("Thread not found: {thread_id}"), "NOT_FOUND")
            })?;
        let current_title = thread["title"].as_str().unwrap_or("").to_string();
        let before_seq = guard
            .get_thread_high_water_sequence(thread_id)
            .map_err(|e| RpcError::new(e.to_string()))?;
        let messages = guard
            .list_thread_messages_json(thread_id)
            .map_err(|e| RpcError::new(e.to_string()))?;
        let first_user = messages
            .iter()
            .find(|m| {
                m["role"].as_str() == Some("user")
                    && m["text"].as_str().is_some_and(|t| !t.trim().is_empty())
            })
            .and_then(|m| m["text"].as_str().map(ToString::to_string));
        let fallback_any = first_user.or_else(|| {
            messages
                .iter()
                .find(|m| m["text"].as_str().is_some_and(|t| !t.trim().is_empty()))
                .and_then(|m| m["text"].as_str().map(ToString::to_string))
        });
        (current_title, before_seq, fallback_any)
    };

    let Some(next_title) = context_text.as_deref().and_then(derive_thread_title_from_text) else {
        return Ok(json!({ "status": "no-context", "title": Value::Null }));
    };
    if next_title == current_title {
        return Ok(json!({ "status": "unchanged", "title": current_title }));
    }

    {
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        let after_seq = guard
            .get_thread_high_water_sequence(thread_id)
            .map_err(|e| RpcError::new(e.to_string()))?;
        if after_seq != before_seq {
            return Ok(json!({ "status": "stale", "title": Value::Null }));
        }
        let updated = guard
            .update_thread_title_if_live(thread_id, &next_title)
            .map_err(|e| RpcError::new(e.to_string()))?;
        if !updated {
            return Ok(json!({ "status": "stale", "title": Value::Null }));
        }
    }

    let updated_at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let _ = emit_domain_event(
        state,
        "thread",
        thread_id,
        "thread.meta-updated",
        None,
        json!({
            "threadId": thread_id,
            "title": next_title,
            "updatedAt": updated_at,
        }),
    );
    Ok(json!({ "status": "renamed", "title": next_title }))
}

#[cfg(test)]
mod search_tests {
    use super::*;

    #[test]
    fn tokenizes_and_builds_excerpts() {
        assert_eq!(tokenize_thread_search_query("  Foo  bar foo "), vec!["foo", "bar"]);
        assert_eq!(build_thread_search_excerpt("short  text", "text", &["text".into()]), "short text");
        let long = format!("{} needle {}", "a ".repeat(300), "b ".repeat(300));
        let excerpt = build_thread_search_excerpt(&long, "needle", &["needle".into()]);
        assert!(excerpt.starts_with("...") && excerpt.ends_with("..."));
        assert!(excerpt.contains("needle"));
        assert!(excerpt.chars().count() <= SEARCH_THREADS_MAX_EXCERPT_LENGTH);
    }

    #[test]
    fn settle_turn_dispatch_rejects_unknown_and_accepts_recorded_commands() {
        let state = AppState::with_db(None, None);
        let cmd = json!({
            "type": "thread.turn.start",
            "commandId": "cmd-unknown-1",
            "threadId": "t-1",
        });
        let settled = handle_settle_turn_dispatch(&state, &json!({ "command": cmd }))
            .expect("settle unknown");
        assert_eq!(settled["status"], "rejected");

        // Pre-recorded accepted receipt resolves as accepted.
        record_command_receipt(&state, Some("cmd-ok-1"), "thread", "t-1", 42);
        let accepted = handle_settle_turn_dispatch(
            &state,
            &json!({
                "command": {
                    "type": "thread.turn.start",
                    "commandId": "cmd-ok-1",
                    "threadId": "t-1",
                }
            }),
        )
        .expect("settle accepted");
        assert_eq!(accepted["status"], "accepted");
        assert_eq!(accepted["sequence"], 42);
    }

    #[test]
    fn regenerate_thread_title_handles_no_context_renamed_and_unchanged() {
        let state = AppState::with_db(None, None);
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_thread(
                "t-title",
                "p-1",
                "New thread",
                r#"{"provider":"codex","model":"gpt-5.4"}"#,
                "approval-required",
                "default",
                None,
                None,
                "local",
                &now,
                &now,
            )
            .expect("seed thread");
        }
        let empty = handle_regenerate_thread_title(&state, &json!({ "threadId": "t-title" }))
            .expect("no-context");
        assert_eq!(empty["status"], "no-context");
        assert_eq!(empty["title"], Value::Null);

        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.insert_thread_message(
                "t-title",
                "m-1",
                Some("turn-1"),
                "user",
                "# Fix WebSocket reconnect timeout\nDetails here.",
                false,
                &now,
            )
            .expect("seed msg");
        }
        let renamed = handle_regenerate_thread_title(&state, &json!({ "threadId": "t-title" }))
            .expect("renamed");
        assert_eq!(renamed["status"], "renamed");
        assert_eq!(renamed["title"], "Fix WebSocket reconnect timeout");

        let unchanged = handle_regenerate_thread_title(&state, &json!({ "threadId": "t-title" }))
            .expect("unchanged");
        assert_eq!(unchanged["status"], "unchanged");
        assert_eq!(unchanged["title"], "Fix WebSocket reconnect timeout");
    }

    #[test]
    fn inline_visual_reads_stored_html_and_reports_missing_code() {
        let tmp = std::env::temp_dir().join(format!("saint-vis-test-{}", Uuid::new_v4()));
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
        let state = AppState::from_config(cfg);
        let visual_id = "vis_0123456789abcdef0123456789abcdef";
        let missing = read_inline_visual(
            &state,
            &json!({ "threadId": "t-vis", "visualId": visual_id }),
        )
        .expect_err("missing visual");
        assert_eq!(missing.code.as_deref(), Some("inline-visual-missing"));

        let mut hasher = Sha256::new();
        hasher.update(b"t-vis");
        let dir = state
            .config
            .attachments_dir
            .join("visuals")
            .join(hex::encode(hasher.finalize()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join(format!("{visual_id}.html")), "<h1>Chart</h1>").expect("write");

        let found = read_inline_visual(
            &state,
            &json!({ "threadId": "t-vis", "visualId": visual_id }),
        )
        .expect("found visual");
        assert_eq!(found["visualId"], visual_id);
        assert_eq!(found["html"], "<h1>Chart</h1>");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
