//! Native RPC handlers for `orchestration.*` — event-sourced command dispatch,
//! projections backed by `saint-sqlite`, realtime broadcast subscriptions, and
//! live streaming turn execution across Claude, Antigravity (`agy`), Codex, and other CLIs.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, atomic::Ordering},
};

use chrono::Utc;
use saint_providers::generic_cli::{default_binary_for_provider, resolve_binary_path};
use saint_sqlite::NewOrchestrationEvent;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::{mpsc, oneshot},
};
use uuid::Uuid;

use crate::{
    AppState,
    rpc::{
        server_and_provider::load_settings,
        spawn_broadcast_stream, validate_effort_value,
    },
    rpc_ws::{RpcError, RpcOutcome, encode_chunk},
};

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn build_snapshot(state: &AppState) -> Value {
    let Some(db_mutex) = &state.db else {
        return json!({
            "snapshotSequence": 0,
            "projects": [],
            "threads": [],
            "spaces": [],
            "updatedAt": now_iso(),
        });
    };
    let db = db_mutex.lock().unwrap();
    let projects = db.list_projects_json().unwrap_or_default();
    let threads = db.list_threads_json().unwrap_or_default();
    let spaces = db.list_spaces_json().unwrap_or_default();
    let seq = db.orchestration_max_sequence().unwrap_or(0).max(0);
    json!({
        "snapshotSequence": seq,
        "projects": projects,
        "threads": threads,
        "spaces": spaces,
        "updatedAt": now_iso(),
    })
}

fn build_shell_snapshot(state: &AppState) -> Value {
    let Some(db_mutex) = &state.db else {
        return json!({
            "snapshotSequence": 0,
            "projects": [],
            "threads": [],
            "spaces": [],
            "updatedAt": now_iso(),
        });
    };
    let db = db_mutex.lock().unwrap();
    let projects: Vec<Value> = db
        .list_projects_json()
        .unwrap_or_default()
        .into_iter()
        .map(strip_deleted_at)
        .collect();
    let threads = db.list_threads_shell_json().unwrap_or_default();
    let spaces: Vec<Value> = db
        .list_spaces_json()
        .unwrap_or_default()
        .into_iter()
        .map(strip_deleted_at)
        .collect();
    let seq = db.orchestration_max_sequence().unwrap_or(0).max(0);
    json!({
        "snapshotSequence": seq,
        "projects": projects,
        "threads": threads,
        "spaces": spaces,
        "updatedAt": now_iso(),
    })
}

fn strip_deleted_at(mut v: Value) -> Value {
    if let Some(obj) = v.as_object_mut() {
        obj.remove("deletedAt");
    }
    v
}

fn emit_shell_event(state: &AppState, event: Value) {
    let _ = state.events.orchestration_shell.send(event);
}

fn emit_shell_thread_upserted(state: &AppState, thread_id: &str, sequence: i64) {
    let Some(db_mutex) = &state.db else {
        return;
    };
    if let Ok(db) = db_mutex.lock() {
        if let Ok(Some(thread_shell)) = db.get_thread_shell_json(thread_id) {
            emit_shell_event(
                state,
                json!({
                    "kind": "thread-upserted",
                    "sequence": sequence.max(0),
                    "thread": thread_shell,
                }),
            );
        }
    }
}

fn emit_shell_project_upserted(state: &AppState, project_id: &str, sequence: i64) {
    let Some(db_mutex) = &state.db else {
        return;
    };
    if let Ok(db) = db_mutex.lock() {
        if let Ok(Some(proj)) = db.get_project_json(project_id) {
            emit_shell_event(
                state,
                json!({
                    "kind": "project-upserted",
                    "sequence": sequence.max(0),
                    "project": strip_deleted_at(proj),
                }),
            );
        }
    }
}

fn emit_shell_space_upserted(state: &AppState, space_id: &str, sequence: i64) {
    let Some(db_mutex) = &state.db else {
        return;
    };
    if let Ok(db) = db_mutex.lock() {
        if let Ok(Some(space)) = db.get_space_json(space_id) {
            emit_shell_event(
                state,
                json!({
                    "kind": "space-upserted",
                    "sequence": sequence.max(0),
                    "space": strip_deleted_at(space),
                }),
            );
        }
    }
}

fn emit_domain_event(
    state: &AppState,
    aggregate_kind: &str,
    stream_id: &str,
    event_type: &str,
    command_id: Option<&str>,
    payload: Value,
) -> i64 {
    let occurred_at = now_iso();
    let event_id = format!("ev-{}", Uuid::new_v4());
    let seq = if let Some(db_mutex) = &state.db {
        let db = db_mutex.lock().unwrap();
        let mut new_ev = NewOrchestrationEvent {
            event_id: event_id.clone(),
            aggregate_kind: aggregate_kind.to_string(),
            stream_id: stream_id.to_string(),
            stream_version: 1,
            event_type: event_type.to_string(),
            occurred_at: occurred_at.clone(),
            command_id: command_id.map(ToString::to_string),
            causation_event_id: None,
            correlation_id: command_id.map(ToString::to_string),
            actor_kind: "client".to_string(),
            payload_json: payload.to_string(),
            metadata_json: "{}".to_string(),
        };
        match db.append_orchestration_event_auto(&mut new_ev) {
            Ok((s, _)) => {
                state.event_seq.fetch_max(s, Ordering::SeqCst);
                s
            }
            Err(err) => {
                tracing::warn!(%err, %event_type, %stream_id, "failed to persist orchestration event");
                state.event_seq.fetch_add(1, Ordering::SeqCst) + 1
            }
        }
    } else {
        state.event_seq.fetch_add(1, Ordering::SeqCst) + 1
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
        "correlationId": command_id,
        "metadata": {},
        "payload": payload,
    });
    let _ = state.events.orchestration.send(envelope);
    seq
}

fn event_row_to_json(r: saint_sqlite::OrchestrationEventRow) -> Value {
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
}

const SEARCH_THREADS_DEFAULT_LIMIT: usize = 20;
const SEARCH_THREADS_MAX_LIMIT: usize = 50;
const SEARCH_THREADS_MAX_EXCERPT_LENGTH: usize = 320;
const SEARCH_EXCERPT_CONTEXT_BEFORE: usize = 80;
const SEARCH_ELLIPSIS: &str = "...";

fn normalize_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tokenize_thread_search_query(query: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    for token in normalize_whitespace(query).to_lowercase().split(' ') {
        if !token.is_empty() && !tokens.iter().any(|t| t == token) {
            tokens.push(token.to_string());
        }
    }
    tokens
}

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

async fn thread_transcript(state: &Arc<AppState>, thread_id: &str) -> Result<Value, RpcError> {
    let Some(db_mutex) = &state.db else {
        return Err(RpcError::new("Thread transcripts need the Saint database."));
    };
    let binding = {
        let db = db_mutex
            .lock()
            .map_err(|_| RpcError::new("Saint database is unavailable."))?;
        db.get_provider_session_binding(thread_id)
            .map_err(|error| RpcError::new(format!("Failed to locate the thread transcript: {error}")))?
    };
    let Some((provider, cursor)) = binding else {
        return Ok(json!({ "provider": Value::Null, "transcriptPath": Value::Null }));
    };
    let homes = crate::provider_transcripts::homes_from_settings(&load_settings(state));
    let user_home = state.config.home_dir.clone();
    let provider_for_search = provider.clone();
    let path = tokio::task::spawn_blocking(move || {
        crate::provider_transcripts::resolve_provider_transcript_path(
            &provider_for_search,
            &cursor,
            &homes,
            &user_home,
        )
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
    let thread = db.get_thread_json(thread_id).ok()??;
    let snapshot_seq = db.orchestration_max_sequence().unwrap_or(0).max(0);
    Some(json!({
        "snapshotSequence": snapshot_seq,
        "thread": thread,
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
        .unwrap_or_else(now_iso);

    match cmd_type {
        // --- Spaces ---
        "space.create" => {
            let space_id = payload
                .get("spaceId")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("space-{}", Uuid::new_v4()));
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::new("Missing space name."))?;
            let icon = payload
                .get("icon")
                .and_then(Value::as_str)
                .unwrap_or("rocket");
            let owner = payload.get("ownerClientId").and_then(Value::as_str);
            let space_row = if let Some(db) = &state.db {
                db.lock()
                    .unwrap()
                    .upsert_space(&space_id, name, icon, owner, &now, &now)
                    .map_err(|e| RpcError::new(e.to_string()))?
            } else {
                json!({ "sortOrder": 0 })
            };
            let sort_order = space_row["sortOrder"].as_i64().unwrap_or(0);
            let seq = emit_domain_event(
                &state,
                "space",
                &space_id,
                "space.created",
                command_id,
                json!({
                    "spaceId": space_id,
                    "name": name,
                    "icon": icon,
                    "sortOrder": sort_order,
                    "ownerClientId": owner,
                    "createdAt": now,
                    "updatedAt": now,
                }),
            );
            emit_shell_space_upserted(&state, &space_id, seq);
            record_command_receipt(&state, command_id, "space", &space_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "space.meta.update" => {
            let space_id = payload
                .get("spaceId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing spaceId."))?;
            let name = payload.get("name").and_then(Value::as_str);
            let icon = payload.get("icon").and_then(Value::as_str);
            if let Some(db) = &state.db {
                db.lock()
                    .unwrap()
                    .update_space_meta(space_id, name, icon, &now)
                    .map_err(|e| RpcError::new(e.to_string()))?;
            }
            let mut ev_payload = json!({ "spaceId": space_id, "updatedAt": now });
            if let Some(n) = name {
                ev_payload["name"] = json!(n);
            }
            if let Some(i) = icon {
                ev_payload["icon"] = json!(i);
            }
            let seq = emit_domain_event(&state, "space", space_id, "space.meta-updated", command_id, ev_payload);
            emit_shell_space_upserted(&state, space_id, seq);
            record_command_receipt(&state, command_id, "space", space_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "space.delete" => {
            let space_id = payload
                .get("spaceId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing spaceId."))?;
            if let Some(db) = &state.db {
                let _ = db.lock().unwrap().soft_delete_space(space_id, &now);
            }
            let seq = emit_domain_event(
                &state,
                "space",
                space_id,
                "space.deleted",
                command_id,
                json!({ "spaceId": space_id, "deletedAt": now }),
            );
            emit_shell_event(
                &state,
                json!({
                    "kind": "space-removed",
                    "sequence": seq,
                    "spaceId": space_id,
                    "updatedAt": now,
                }),
            );
            record_command_receipt(&state, command_id, "space", space_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "space.reorder" => {
            let space_id = payload
                .get("spaceId")
                .and_then(Value::as_str)
                .unwrap_or("spaces");
            let ordered: Vec<String> = payload
                .get("orderedSpaceIds")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if let Some(db) = &state.db {
                let _ = db.lock().unwrap().reorder_spaces(&ordered, &now);
            }
            let seq = emit_domain_event(
                &state,
                "space",
                space_id,
                "space.order-updated",
                command_id,
                json!({
                    "spaceId": space_id,
                    "orderedSpaceIds": ordered,
                    "updatedAt": now,
                }),
            );
            emit_shell_event(
                &state,
                json!({
                    "kind": "space-order-updated",
                    "sequence": seq,
                    "orderedSpaceIds": ordered,
                }),
            );
            record_command_receipt(&state, command_id, "space", space_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "space.projects.assign" => {
            let space_id = payload
                .get("spaceId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing spaceId."))?;
            let project_ids: Vec<String> = payload
                .get("projectIds")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if let Some(db) = &state.db {
                let _ = db.lock().unwrap().assign_projects_to_space(space_id, &project_ids, &now);
            }
            let mut last_seq = 0;
            for pid in &project_ids {
                last_seq = emit_domain_event(
                    &state,
                    "project",
                    pid,
                    "project.meta-updated",
                    command_id,
                    json!({
                        "projectId": pid,
                        "spaceId": space_id,
                        "updatedAt": now,
                    }),
                );
                emit_shell_project_upserted(&state, pid, last_seq);
            }
            record_command_receipt(&state, command_id, "space", space_id, last_seq);
            Ok(json!({ "sequence": last_seq }))
        }

        // --- Projects ---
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

            if !Path::new(&workspace_root).is_dir() {
                return Err(RpcError::with_code(
                    format!("Project directory does not exist: {workspace_root}"),
                    "ORCHESTRATION_COMMAND_REJECTED",
                ));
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
                            format!(
                                "Orchestration command invariant failed (project.create): Project '{existing_id}' already uses workspace root '{workspace_root}'."
                            ),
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
            emit_shell_project_upserted(&state, &project_id, seq);
            record_command_receipt(&state, command_id, "project", &project_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "project.meta.update" => {
            let project_id = payload
                .get("projectId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing projectId."))?;
            let title = payload.get("title").and_then(Value::as_str);
            let workspace_root = payload.get("workspaceRoot").and_then(Value::as_str);
            let kind = payload.get("kind").and_then(Value::as_str);
            let is_pinned = payload.get("isPinned").and_then(Value::as_bool);
            let scripts_json = payload.get("scripts").map(Value::to_string);
            let default_model_patch = payload
                .get("defaultModelSelection")
                .map(|v| (!v.is_null()).then(|| v.to_string()));
            let space_id_patch = payload.get("spaceId").map(|v| v.as_str());

            if let Some(db) = &state.db {
                db.lock()
                    .unwrap()
                    .update_project_meta(
                        project_id,
                        title,
                        workspace_root,
                        kind,
                        default_model_patch.as_ref().map(|o| o.as_deref()),
                        scripts_json.as_deref(),
                        is_pinned,
                        space_id_patch,
                        &now,
                    )
                    .map_err(|e| RpcError::new(e.to_string()))?;
            }

            let mut ev_payload = json!({ "projectId": project_id, "updatedAt": now });
            for key in [
                "title",
                "workspaceRoot",
                "kind",
                "defaultModelSelection",
                "scripts",
                "isPinned",
                "spaceId",
            ] {
                if let Some(v) = payload.get(key) {
                    ev_payload[key] = v.clone();
                }
            }
            let seq = emit_domain_event(
                &state,
                "project",
                project_id,
                "project.meta-updated",
                command_id,
                ev_payload,
            );
            emit_shell_project_upserted(&state, project_id, seq);
            record_command_receipt(&state, command_id, "project", project_id, seq);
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
            emit_shell_event(
                &state,
                json!({
                    "kind": "project-removed",
                    "sequence": seq,
                    "projectId": project_id,
                }),
            );
            record_command_receipt(&state, command_id, "project", project_id, seq);
            Ok(json!({ "sequence": seq }))
        }

        // --- Threads ---
        "thread.create" | "thread.fork.create" | "thread.handoff.create" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("thread-{}", Uuid::new_v4()));
            let project_id = payload
                .get("projectId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing projectId."))?;
            let title = payload
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("New thread");
            let model_selection = payload
                .get("modelSelection")
                .cloned()
                .unwrap_or_else(|| json!({ "provider": "claudeAgent", "model": "claude-sonnet-4-6" }));
            validate_effort_value(&model_selection, "Thread")?;
            let runtime_mode = payload
                .get("runtimeMode")
                .and_then(Value::as_str)
                .unwrap_or("full-access");
            let interaction_mode = payload
                .get("interactionMode")
                .and_then(Value::as_str)
                .unwrap_or("default");
            let branch = payload.get("branch").and_then(Value::as_str);
            let worktree_path = payload.get("worktreePath").and_then(Value::as_str);
            let env_mode = payload
                .get("envMode")
                .and_then(Value::as_str)
                .unwrap_or("local");

            if let Some(db_mutex) = &state.db {
                let db = db_mutex.lock().unwrap();
                db.upsert_thread(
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
                if let Some(wd) = payload.get("workingDirectory").and_then(Value::as_str) {
                    let _ = db.update_thread_meta_patch(
                        &thread_id,
                        None,
                        None,
                        None,
                        None,
                        Some(Some(wd)),
                        None,
                        None,
                        None,
                        None,
                        None,
                        &now,
                    );
                }
                // Import messages for fork/handoff threads.
                if let Some(imported) = payload.get("importedMessages").and_then(Value::as_array) {
                    let source = if cmd_type == "thread.fork.create" {
                        "fork-import"
                    } else {
                        "handoff-import"
                    };
                    for m in imported {
                        let mid = m
                            .get("messageId")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("msg-{}", Uuid::new_v4()));
                        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
                        let text = m.get("text").and_then(Value::as_str).unwrap_or("");
                        let created = m.get("createdAt").and_then(Value::as_str).unwrap_or(&now);
                        let updated = m.get("updatedAt").and_then(Value::as_str).unwrap_or(created);
                        let att_json = m.get("attachments").map(Value::to_string);
                        let _ = db.upsert_thread_message_full(
                            &thread_id,
                            &mid,
                            None,
                            role,
                            text,
                            false,
                            att_json.as_deref(),
                            None,
                            None,
                            source,
                            None,
                            m.get("dispatchOrigin").and_then(Value::as_str),
                            created,
                            updated,
                        );
                    }
                }
            }
            let handoff_meta = if cmd_type == "thread.handoff.create" {
                payload
                    .get("sourceThreadId")
                    .and_then(Value::as_str)
                    .map(|src_id| {
                        let src_provider = state
                            .db
                            .as_ref()
                            .and_then(|m| m.lock().ok())
                            .and_then(|db| db.get_thread_json(src_id).ok().flatten())
                            .and_then(|t| {
                                t.get("modelSelection")
                                    .and_then(|ms| ms.get("provider"))
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string)
                            })
                            .unwrap_or_else(|| "claudeAgent".to_string());
                        json!({
                            "sourceThreadId": src_id,
                            "sourceProvider": src_provider,
                        })
                    })
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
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
                    "workingDirectory": payload.get("workingDirectory").and_then(Value::as_str),
                    "isPinned": payload.get("isPinned").and_then(Value::as_bool).unwrap_or(false),
                    "parentThreadId": payload.get("parentThreadId").and_then(Value::as_str),
                    "forkSourceThreadId": if cmd_type == "thread.fork.create" {
                        payload.get("sourceThreadId").and_then(Value::as_str)
                    } else {
                        None
                    },
                    "handoff": handoff_meta,
                    "createdAt": now,
                    "updatedAt": now,
                }),
            );
            emit_shell_thread_upserted(&state, &thread_id, seq);
            record_command_receipt(&state, command_id, "thread", &thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.meta.update" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let title = payload.get("title").and_then(Value::as_str);
            let branch_patch = payload.get("branch").map(|v| v.as_str());
            let worktree_patch = payload.get("worktreePath").map(|v| v.as_str());
            let working_dir_patch = payload.get("workingDirectory").map(|v| v.as_str());
            let is_pinned = payload.get("isPinned").and_then(Value::as_bool);
            let snoozed_patch = payload.get("snoozedUntil").map(|v| v.as_str());
            let settled_patch = payload.get("settledAt").map(|v| v.as_str());
            let notes_patch = payload.get("notes").map(|v| v.as_str());
            let goal_patch = payload.get("goal").map(|v| v.as_str());
            let model_json = payload.get("modelSelection").map(Value::to_string);
            if let Some(ms) = payload.get("modelSelection") {
                validate_effort_value(ms, "Thread")?;
            }
            let is_provider_handoff = payload
                .get("providerHandoff")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let prior_model_selection = if is_provider_handoff {
                state
                    .db
                    .as_ref()
                    .and_then(|m| m.lock().ok())
                    .and_then(|db| db.get_thread_json(thread_id).ok().flatten())
                    .and_then(|t| t.get("modelSelection").cloned())
            } else {
                None
            };
            if let Some(db) = &state.db {
                let guard = db.lock().unwrap();
                guard
                    .update_thread_meta_patch(
                        thread_id,
                        title,
                        model_json.as_deref(),
                        branch_patch,
                        worktree_patch,
                        working_dir_patch,
                        is_pinned,
                        snoozed_patch,
                        settled_patch,
                        notes_patch,
                        goal_patch,
                        &now,
                    )
                    .map_err(|e| RpcError::new(e.to_string()))?;
                if is_provider_handoff {
                    let _ = guard.clear_provider_session_runtime(thread_id);
                }
            }
            let mut meta_payload = json!({
                "threadId": thread_id,
                "updatedAt": now,
            });
            if let Some(obj) = meta_payload.as_object_mut() {
                for key in [
                    "title",
                    "modelSelection",
                    "envMode",
                    "branch",
                    "worktreePath",
                    "workingDirectory",
                    "isPinned",
                    "snoozedUntil",
                    "settledAt",
                    "notes",
                    "goal",
                    "goalStartedAt",
                    "goalPausedAt",
                ] {
                    if let Some(v) = payload.get(key) {
                        obj.insert(key.into(), v.clone());
                    }
                }
            }
            let mut seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.meta-updated",
                command_id,
                meta_payload,
            );
            if is_provider_handoff {
                if let Some(target_ms) = payload.get("modelSelection") {
                    let source_ms = prior_model_selection
                        .unwrap_or_else(|| json!({ "provider": "claudeAgent", "model": "claude-sonnet-4-6" }));
                    let source_provider = source_ms
                        .get("provider")
                        .and_then(Value::as_str)
                        .unwrap_or("claudeAgent");
                    let source_model = source_ms
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or("claude-sonnet-4-6");
                    let target_provider = target_ms
                        .get("provider")
                        .and_then(Value::as_str)
                        .unwrap_or("claudeAgent");
                    let target_model = target_ms
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or("claude-sonnet-4-6");
                    let act_id = command_id
                        .filter(|id| !id.trim().is_empty())
                        .map(|id| format!("provider-handoff:{id}"))
                        .unwrap_or_else(|| format!("provider-handoff:{}", Uuid::new_v4()));
                    let summary = format!("Handed off from {source_provider} to {target_provider}");
                    let handoff_payload = json!({
                        "sourceProvider": source_provider,
                        "sourceModel": source_model,
                        "targetProvider": target_provider,
                        "targetModel": target_model,
                        "sourceModelSelection": source_ms,
                        "targetModelSelection": target_ms,
                        "contextText": Value::Null,
                    });
                    if let Some(db) = &state.db {
                        if let Ok(guard) = db.lock() {
                            let _ = guard.insert_thread_activity(
                                &act_id,
                                thread_id,
                                None,
                                "info",
                                "provider.handoff",
                                &summary,
                                &handoff_payload.to_string(),
                                None,
                                &now,
                            );
                        }
                    }
                    seq = emit_domain_event(
                        &state,
                        "thread",
                        thread_id,
                        "thread.activity-appended",
                        command_id,
                        json!({
                            "threadId": thread_id,
                            "activity": {
                                "id": act_id,
                                "tone": "info",
                                "kind": "provider.handoff",
                                "summary": summary,
                                "payload": handoff_payload,
                                "turnId": Value::Null,
                                "createdAt": now,
                            }
                        }),
                    );
                }
            }
            emit_shell_thread_upserted(&state, thread_id, seq);
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.runtime-mode.set" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let runtime_mode = payload
                .get("runtimeMode")
                .and_then(Value::as_str)
                .unwrap_or("full-access");
            if let Some(db) = &state.db {
                let _ = db
                    .lock()
                    .unwrap()
                    .update_thread_runtime_mode(thread_id, runtime_mode, &now);
            }
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.runtime-mode-set",
                command_id,
                json!({
                    "threadId": thread_id,
                    "runtimeMode": runtime_mode,
                    "updatedAt": now,
                }),
            );
            emit_shell_thread_upserted(&state, thread_id, seq);
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.interaction-mode.set" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let interaction_mode = payload
                .get("interactionMode")
                .and_then(Value::as_str)
                .unwrap_or("default");
            if let Some(db) = &state.db {
                let _ = db
                    .lock()
                    .unwrap()
                    .update_thread_interaction_mode(thread_id, interaction_mode, &now);
            }
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.interaction-mode-set",
                command_id,
                json!({
                    "threadId": thread_id,
                    "interactionMode": interaction_mode,
                    "updatedAt": now,
                }),
            );
            emit_shell_thread_upserted(&state, thread_id, seq);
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
            emit_shell_thread_upserted(&state, thread_id, seq);
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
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
            emit_shell_thread_upserted(&state, thread_id, seq);
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.delete" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            cancel_active_turn(&state, thread_id).await;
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
            emit_shell_event(
                &state,
                json!({
                    "kind": "thread-removed",
                    "sequence": seq,
                    "threadId": thread_id,
                }),
            );
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.turn.interrupt" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let turn_id = payload.get("turnId").and_then(Value::as_str);
            cancel_active_turn(&state, thread_id).await;
            let mut ev_payload = json!({ "threadId": thread_id, "createdAt": now });
            if let Some(tid) = turn_id {
                ev_payload["turnId"] = json!(tid);
            }
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.turn-interrupt-requested",
                command_id,
                ev_payload,
            );
            settle_thread_session(&state, thread_id, "interrupted", None, None, None, None);
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.session.stop" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            cancel_active_turn(&state, thread_id).await;
            if let Ok(mut map) = state.claude_sessions.lock() {
                map.remove(thread_id);
            }
            if let Some(db) = &state.db {
                let _ = db.lock().unwrap().clear_provider_session_runtime(thread_id);
            }
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.session-stop-requested",
                command_id,
                json!({ "threadId": thread_id, "createdAt": now }),
            );
            settle_thread_session(&state, thread_id, "stopped", None, None, None, None);
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.approval.respond" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let request_id = payload
                .get("requestId")
                .and_then(Value::as_str)
                .unwrap_or("req");
            let decision = payload
                .get("decision")
                .and_then(Value::as_str)
                .unwrap_or("accept");
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.approval-response-requested",
                command_id,
                json!({
                    "threadId": thread_id,
                    "requestId": request_id,
                    "decision": decision,
                    "createdAt": now,
                }),
            );
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.user-input.respond" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let request_id = payload
                .get("requestId")
                .and_then(Value::as_str)
                .unwrap_or("req");
            let answers = payload.get("answers").cloned().unwrap_or_else(|| json!({}));
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.user-input-response-requested",
                command_id,
                json!({
                    "threadId": thread_id,
                    "requestId": request_id,
                    "answers": answers,
                    "createdAt": now,
                }),
            );
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.pinned-message.add"
        | "thread.pinned-message.remove"
        | "thread.pinned-message.done.set"
        | "thread.pinned-message.label.set" => {
            handle_pinned_message_command(&state, cmd_type, &payload, command_id, &now)
        }
        "thread.turn.start" | "thread.message.edit-and-resend" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let message_text = payload
                .pointer("/message/text")
                .or_else(|| payload.get("text"))
                .or_else(|| payload.get("prompt"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let message_id = payload
                .pointer("/message/messageId")
                .or_else(|| payload.get("messageId"))
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("msg-{}", Uuid::new_v4()));
            let turn_id = format!("turn-{}", Uuid::new_v4());

            if let Some(ms) = payload.get("modelSelection") {
                validate_effort_value(ms, "Turn")?;
            }

            // Read persisted thread + project metadata so omitted modelSelection / cwd / modes resolve cleanly.
            let (
                effective_model_selection,
                effective_runtime_mode,
                effective_interaction_mode,
                effective_cwd,
                current_title,
            ) = resolve_thread_execution_context(&state, thread_id, &payload);

            let attachments = payload
                .pointer("/message/attachments")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let skills = payload
                .pointer("/message/skills")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mentions = payload
                .pointer("/message/mentions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let dispatch_mode = payload
                .get("dispatchMode")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "queue" | "steer"))
                .unwrap_or("queue");
            let dispatch_origin = payload
                .get("dispatchOrigin")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "user" | "automation" | "agent"));

            let provider = effective_model_selection
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("claudeAgent")
                .to_string();
            let provider_instance_id = effective_model_selection
                .get("instanceId")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| provider.clone());

            // 1. Persist user message, running turn, and running session in SQLite.
            if let Some(db_mutex) = &state.db {
                let db = db_mutex.lock().unwrap();
                let att_json = (!attachments.is_empty()).then(|| Value::Array(attachments.clone()).to_string());
                let sk_json = (!skills.is_empty()).then(|| Value::Array(skills.clone()).to_string());
                let mn_json = (!mentions.is_empty()).then(|| Value::Array(mentions.clone()).to_string());
                let _ = db.upsert_thread_message_full(
                    thread_id,
                    &message_id,
                    Some(&turn_id),
                    "user",
                    message_text,
                    false,
                    att_json.as_deref(),
                    sk_json.as_deref(),
                    mn_json.as_deref(),
                    "native",
                    Some(dispatch_mode),
                    dispatch_origin,
                    &now,
                    &now,
                );
                let _ = db.update_thread_last_message_at(
                    thread_id,
                    &now,
                    dispatch_origin.is_none() || dispatch_origin == Some("user"),
                );
                let _ = db.upsert_projection_turn(
                    thread_id,
                    &turn_id,
                    Some(&message_id),
                    None,
                    "running",
                    &now,
                    Some(&now),
                    None,
                    None,
                    None,
                    None,
                    "[]",
                );
                let _ = db.update_thread_latest_turn(thread_id, Some(&turn_id), &now);
                let _ = db.upsert_thread_session(
                    thread_id,
                    "running",
                    Some(&provider),
                    Some(&provider_instance_id),
                    &effective_runtime_mode,
                    Some(&turn_id),
                    None,
                    &now,
                );
            }

            // 2. Emit 100% schema-valid `thread.message-sent`, `thread.turn-start-requested`, and `thread.session-set`.
            let mut msg_payload = json!({
                "threadId": thread_id,
                "messageId": message_id,
                "role": "user",
                "text": message_text,
                "turnId": turn_id,
                "streaming": false,
                "source": "native",
                "dispatchMode": dispatch_mode,
                "createdAt": now,
                "updatedAt": now,
            });
            if !attachments.is_empty() {
                msg_payload["attachments"] = Value::Array(attachments.clone());
            }
            if !skills.is_empty() {
                msg_payload["skills"] = Value::Array(skills);
            }
            if !mentions.is_empty() {
                msg_payload["mentions"] = Value::Array(mentions);
            }
            if let Some(orig) = dispatch_origin {
                msg_payload["dispatchOrigin"] = Value::String(orig.to_string());
            }
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.message-sent",
                command_id,
                msg_payload,
            );

            let _ = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.turn-start-requested",
                command_id,
                json!({
                    "threadId": thread_id,
                    "messageId": message_id,
                    "modelSelection": effective_model_selection,
                    "dispatchMode": dispatch_mode,
                    "runtimeMode": effective_runtime_mode,
                    "interactionMode": effective_interaction_mode,
                    "createdAt": now,
                }),
            );

            let session_seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.session-set",
                command_id,
                json!({
                    "threadId": thread_id,
                    "session": {
                        "threadId": thread_id,
                        "status": "running",
                        "providerName": provider,
                        "providerInstanceId": provider_instance_id,
                        "runtimeMode": effective_runtime_mode,
                        "activeTurnId": turn_id,
                        "lastError": Value::Null,
                        "lastActivityAt": now,
                        "lastProgressAt": now,
                        "updatedAt": now,
                    }
                }),
            );
            emit_shell_thread_upserted(&state, thread_id, session_seq);
            record_command_receipt(&state, command_id, "thread", thread_id, seq);

            // Auto-title brand-new threads from the first user prompt.
            if current_title == "New thread" || current_title.trim().is_empty() {
                if let Some(derived) = derive_thread_title_from_text(message_text) {
                    if let Some(db) = &state.db {
                        let _ = db.lock().unwrap().update_thread_title_if_live(thread_id, &derived);
                    }
                    let title_seq = emit_domain_event(
                        &state,
                        "thread",
                        thread_id,
                        "thread.meta-updated",
                        None,
                        json!({
                            "threadId": thread_id,
                            "title": derived,
                            "updatedAt": now_iso(),
                        }),
                    );
                    emit_shell_thread_upserted(&state, thread_id, title_seq);
                }
            }

            // 3. Spawn real streaming provider execution in background.
            let mut full_prompt = message_text.to_string();
            if !attachments.is_empty() {
                let mut att_notes = Vec::new();
                for att in &attachments {
                    if let (Some(id), Some(name)) = (
                        att.get("id").and_then(Value::as_str),
                        att.get("name").and_then(Value::as_str),
                    ) {
                        if let Some(p) = find_attachment_path(&state.config.attachments_dir, id) {
                            att_notes.push(format!("[Attached file: {name} at {}]", p.display()));
                        }
                    } else if att.get("type").and_then(Value::as_str) == Some("assistant-selection") {
                        if let Some(sel) = att.get("text").and_then(Value::as_str) {
                            att_notes.push(format!("Selected excerpt:\n> {sel}"));
                        }
                    }
                }
                if !att_notes.is_empty() {
                    if !full_prompt.is_empty() {
                        full_prompt.push_str("\n\n");
                    }
                    full_prompt.push_str(&att_notes.join("\n"));
                }
            }

            if !full_prompt.trim().is_empty() {
                let req = LiveTurnRequest {
                    state: state.clone(),
                    thread_id: thread_id.to_string(),
                    turn_id: turn_id.clone(),
                    command_id: command_id.map(ToString::to_string),
                    model_selection: effective_model_selection,
                    runtime_mode: effective_runtime_mode,
                    interaction_mode: effective_interaction_mode,
                    prompt: full_prompt,
                    cwd: effective_cwd,
                };
                tokio::spawn(async move {
                    run_live_provider_turn(req).await;
                });
            } else {
                settle_thread_session(
                    &state,
                    thread_id,
                    "ready",
                    Some(&provider),
                    Some(&provider_instance_id),
                    Some(&effective_runtime_mode),
                    None,
                );
            }

            Ok(json!({ "sequence": seq }))
        }
        "thread.task.stop" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let task_id = payload.get("taskId").and_then(Value::as_str).unwrap_or("task");
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.task-stop-requested",
                command_id,
                json!({ "threadId": thread_id, "taskId": task_id, "createdAt": now }),
            );
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.task.background" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let tool_use_id = payload
                .get("toolUseId")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.task-background-requested",
                command_id,
                json!({ "threadId": thread_id, "toolUseId": tool_use_id, "createdAt": now }),
            );
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.checkpoint.revert" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let turn_count = payload.get("turnCount").and_then(Value::as_u64).unwrap_or(0);
            let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("thread");
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.checkpoint-revert-requested",
                command_id,
                json!({
                    "threadId": thread_id,
                    "turnCount": turn_count,
                    "scope": scope,
                    "createdAt": now,
                }),
            );
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.conversation.rollback" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let message_id = payload
                .get("messageId")
                .and_then(Value::as_str)
                .unwrap_or("msg");
            let num_turns = payload.get("numTurns").and_then(Value::as_u64).unwrap_or(1);
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.conversation-rollback-requested",
                command_id,
                json!({
                    "threadId": thread_id,
                    "messageId": message_id,
                    "numTurns": num_turns,
                    "createdAt": now,
                }),
            );
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        other => Err(RpcError::with_code(
            format!("Unsupported orchestration command: {other}"),
            "ORCHESTRATION_COMMAND_REJECTED",
        )),
    }
}

fn handle_pinned_message_command(
    state: &AppState,
    cmd_type: &str,
    payload: &Value,
    command_id: Option<&str>,
    now: &str,
) -> Result<Value, RpcError> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new("Missing threadId."))?;
    let message_id = payload
        .get("messageId")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new("Missing messageId."))?;

    let mut pins: Vec<Value> = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.get_thread_json(thread_id).ok().flatten())
        .and_then(|t| t.get("pinnedMessages").and_then(Value::as_array).cloned())
        .unwrap_or_default();

    let (event_type, ev_payload) = match cmd_type {
        "thread.pinned-message.add" => {
            let label = payload.get("label").and_then(Value::as_str);
            let pin = json!({
                "messageId": message_id,
                "label": label,
                "done": false,
                "pinnedAt": now,
            });
            pins.retain(|p| p["messageId"].as_str() != Some(message_id));
            pins.push(pin.clone());
            (
                "thread.pinned-message-added",
                json!({ "threadId": thread_id, "pin": pin, "updatedAt": now }),
            )
        }
        "thread.pinned-message.remove" => {
            pins.retain(|p| p["messageId"].as_str() != Some(message_id));
            (
                "thread.pinned-message-removed",
                json!({ "threadId": thread_id, "messageId": message_id, "updatedAt": now }),
            )
        }
        "thread.pinned-message.done.set" => {
            let done = payload.get("done").and_then(Value::as_bool).unwrap_or(false);
            for p in &mut pins {
                if p["messageId"].as_str() == Some(message_id) {
                    p["done"] = json!(done);
                }
            }
            (
                "thread.pinned-message-done-set",
                json!({ "threadId": thread_id, "messageId": message_id, "done": done, "updatedAt": now }),
            )
        }
        _ => {
            let label = payload.get("label").and_then(Value::as_str);
            for p in &mut pins {
                if p["messageId"].as_str() == Some(message_id) {
                    p["label"] = json!(label);
                }
            }
            (
                "thread.pinned-message-label-set",
                json!({ "threadId": thread_id, "messageId": message_id, "label": label, "updatedAt": now }),
            )
        }
    };

    if let Some(db) = &state.db {
        let _ = db
            .lock()
            .unwrap()
            .update_thread_pinned_messages(thread_id, &Value::Array(pins).to_string(), now);
    }
    let seq = emit_domain_event(state, "thread", thread_id, event_type, command_id, ev_payload);
    record_command_receipt(state, command_id, "thread", thread_id, seq);
    Ok(json!({ "sequence": seq }))
}

fn find_attachment_path(attachments_dir: &Path, id: &str) -> Option<PathBuf> {
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        return None;
    }
    let rd = std::fs::read_dir(attachments_dir).ok()?;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == id || name.starts_with(&format!("{id}.")) {
            return Some(entry.path());
        }
    }
    None
}

fn resolve_thread_execution_context(
    state: &AppState,
    thread_id: &str,
    payload: &Value,
) -> (Value, String, String, Option<String>, String) {
    let mut model_selection = payload.get("modelSelection").cloned();
    let mut runtime_mode = payload
        .get("runtimeMode")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let mut interaction_mode = payload
        .get("interactionMode")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let mut cwd: Option<String> = None;
    let mut title = String::new();

    if let Some(db_mutex) = &state.db {
        if let Ok(db) = db_mutex.lock() {
            if let Ok(Some(thread)) = db.get_thread_json(thread_id) {
                title = thread["title"].as_str().unwrap_or("").to_string();
                if model_selection.is_none() {
                    if let Some(ms) = thread.get("modelSelection").filter(|v| v.is_object()) {
                        model_selection = Some(ms.clone());
                    }
                }
                if runtime_mode.is_none() {
                    runtime_mode = thread["runtimeMode"].as_str().map(ToString::to_string);
                }
                if interaction_mode.is_none() {
                    interaction_mode = thread["interactionMode"].as_str().map(ToString::to_string);
                }
                cwd = thread["worktreePath"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| thread["workingDirectory"].as_str().filter(|s| !s.trim().is_empty()))
                    .map(ToString::to_string);
                if cwd.is_none() {
                    if let Some(pid) = thread["projectId"].as_str() {
                        if let Ok(Some(proj)) = db.get_project_json(pid) {
                            cwd = proj["workspaceRoot"]
                                .as_str()
                                .filter(|s| !s.trim().is_empty())
                                .map(ToString::to_string);
                        }
                    }
                }
            }
        }
    }

    (
        model_selection
            .unwrap_or_else(|| json!({ "provider": "claudeAgent", "model": "claude-sonnet-4-6" })),
        runtime_mode.unwrap_or_else(|| "full-access".to_string()),
        interaction_mode.unwrap_or_else(|| "default".to_string()),
        cwd,
        title,
    )
}

async fn cancel_active_turn(state: &AppState, thread_id: &str) {
    let tx = state.active_turn_cancels.lock().await.remove(thread_id);
    if let Some(tx) = tx {
        let _ = tx.send(());
    }
}

fn settle_thread_session(
    state: &AppState,
    thread_id: &str,
    status: &str,
    provider_name: Option<&str>,
    provider_instance_id: Option<&str>,
    runtime_mode: Option<&str>,
    last_error: Option<&str>,
) {
    let now = now_iso();
    let rt = runtime_mode.unwrap_or("full-access");
    if let Some(db_mutex) = &state.db {
        if let Ok(db) = db_mutex.lock() {
            let _ = db.upsert_thread_session(
                thread_id,
                status,
                provider_name,
                provider_instance_id,
                rt,
                None,
                last_error,
                &now,
            );
            if let Ok(Some(latest)) = db.get_latest_turn_json(thread_id) {
                if latest["state"].as_str() == Some("running") {
                    if let Some(tid) = latest["turnId"].as_str() {
                        let turn_state = match status {
                            "error" => "error",
                            "interrupted" | "stopped" => "interrupted",
                            _ => "completed",
                        };
                        let _ = db.upsert_projection_turn(
                            thread_id,
                            tid,
                            None,
                            latest["assistantMessageId"].as_str(),
                            turn_state,
                            latest["requestedAt"].as_str().unwrap_or(&now),
                            latest["startedAt"].as_str(),
                            Some(&now),
                            None,
                            None,
                            None,
                            "[]",
                        );
                    }
                }
            }
        }
    }
    let mut sess = json!({
        "threadId": thread_id,
        "status": status,
        "providerName": provider_name,
        "runtimeMode": rt,
        "activeTurnId": Value::Null,
        "lastError": last_error,
        "lastActivityAt": now,
        "lastProgressAt": now,
        "updatedAt": now,
    });
    if let Some(inst) = provider_instance_id {
        sess["providerInstanceId"] = Value::String(inst.to_string());
    }
    let seq = emit_domain_event(
        state,
        "thread",
        thread_id,
        "thread.session-set",
        None,
        json!({
            "threadId": thread_id,
            "session": sess,
        }),
    );
    emit_shell_thread_upserted(state, thread_id, seq);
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
        "orchestration.getSnapshot" => RpcOutcome::Unary(Ok(build_snapshot(&state))),
        "orchestration.getShellSnapshot" => RpcOutcome::Unary(Ok(build_shell_snapshot(&state))),
        "orchestration.getThreadDetailSnapshot" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
            RpcOutcome::Unary(Ok(build_thread_detail_snapshot(&state, thread_id).unwrap_or(Value::Null)))
        }
        "orchestration.getThreadTranscript" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            RpcOutcome::Unary(thread_transcript(&state, &thread_id).await)
        }
        "orchestration.searchThreads" => {
            let query = payload
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let limit = payload
                .get("limit")
                .and_then(Value::as_u64)
                .map_or(SEARCH_THREADS_DEFAULT_LIMIT, |l| {
                    usize::try_from(l).unwrap_or(usize::MAX)
                })
                .clamp(1, SEARCH_THREADS_MAX_LIMIT);
            let tokens = tokenize_thread_search_query(&query);
            let Some(db_mutex) = &state.db else {
                return RpcOutcome::Unary(Ok(json!({ "matches": [] })));
            };
            let rows = match db_mutex.lock() {
                Ok(db) => db.search_thread_messages(&tokens, limit),
                Err(_) => {
                    return RpcOutcome::Unary(Err(RpcError::new(
                        "Saint database is unavailable.",
                    )));
                }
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
                Err(error) => RpcOutcome::Unary(Err(RpcError::new(format!(
                    "Failed to search threads: {error}"
                )))),
            }
        }
        "orchestration.getTurnDiff" | "orchestration.getFullThreadDiff" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let from_turn = payload
                .get("fromTurnCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let to_turn = payload
                .get("toTurnCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cwd = state.db.as_ref().and_then(|db| {
                let db = db.lock().ok()?;
                let thread = db.get_thread_json(&thread_id).ok().flatten()?;
                if let Some(wt) = thread["worktreePath"].as_str().filter(|s| !s.is_empty()) {
                    return Some(wt.to_string());
                }
                let pid = thread["projectId"].as_str()?;
                let proj = db.get_project_json(pid).ok().flatten()?;
                proj["workspaceRoot"].as_str().map(ToString::to_string)
            });
            let diff = if let Some(cwd_str) = cwd {
                tokio::task::spawn_blocking(move || {
                    saint_git::git_read_working_tree_diff(Path::new(&cwd_str)).unwrap_or_default()
                })
                .await
                .unwrap_or_default()
            } else {
                String::new()
            };
            RpcOutcome::Unary(Ok(json!({
                "threadId": thread_id,
                "fromTurnCount": from_turn,
                "toTurnCount": to_turn,
                "diff": diff,
            })))
        }
        "orchestration.replayEvents" => {
            let from_seq = payload
                .get("fromSequenceExclusive")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let thread_filter = payload
                .get("threadId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let limit = payload
                .get("limit")
                .and_then(Value::as_i64)
                .unwrap_or(500)
                .clamp(1, 5000);
            let rows = state
                .db
                .as_ref()
                .and_then(|db| {
                    db.lock()
                        .ok()?
                        .list_orchestration_events_after(from_seq, limit)
                        .ok()
                })
                .unwrap_or_default();
            let events: Vec<Value> = rows
                .into_iter()
                .filter(|r| thread_filter.map_or(true, |tid| r.stream_id == tid))
                .map(event_row_to_json)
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
            // Subscribe BEFORE reading snapshot so no shell mutations are missed in the gap.
            let mut rx = state.events.orchestration_shell.subscribe();
            let snapshot = build_shell_snapshot(&state);
            let snap_seq = snapshot["snapshotSequence"].as_i64().unwrap_or(0);
            let handle = tokio::spawn(async move {
                if out_tx
                    .send(encode_chunk(
                        &request_id,
                        json!({ "kind": "snapshot", "snapshot": snapshot }),
                    ))
                    .await
                    .is_err()
                {
                    return;
                }
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            let ev_seq = ev["sequence"].as_i64().unwrap_or(0);
                            if ev_seq > 0 && ev_seq <= snap_seq {
                                continue;
                            }
                            if out_tx.send(encode_chunk(&request_id, ev)).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            RpcOutcome::Stream(handle)
        }
        "orchestration.subscribeThread" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let after_sequence = payload.get("afterSequence").and_then(Value::as_i64);
            let batch_replay = payload
                .get("batchReplay")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            // Subscribe BEFORE reading snapshot/replay so zero live events are dropped.
            let mut rx = state.events.orchestration.subscribe();
            let Some(snap) = build_thread_detail_snapshot(&state, &thread_id) else {
                return RpcOutcome::Unary(Err(RpcError::with_code(
                    format!("Thread not found: {thread_id}"),
                    "THREAD_SNAPSHOT_NOT_FOUND",
                )));
            };
            let snap_seq = snap["snapshotSequence"].as_i64().unwrap_or(0);

            // Decide whether we can satisfy via cursor-resume replay or need a full snapshot.
            let initial_items: Vec<Value> = if let Some(cursor) = after_sequence {
                let gap: Vec<Value> = state
                    .db
                    .as_ref()
                    .and_then(|db| {
                        db.lock()
                            .ok()?
                            .list_orchestration_events_after(cursor, 501)
                            .ok()
                    })
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|r| r.stream_id == thread_id)
                    .map(event_row_to_json)
                    .collect();
                if gap.len() <= 500 {
                    if gap.is_empty() {
                        Vec::new()
                    } else if batch_replay {
                        vec![json!({ "kind": "replay", "events": gap })]
                    } else {
                        gap.into_iter()
                            .map(|ev| json!({ "kind": "event", "event": ev }))
                            .collect()
                    }
                } else {
                    vec![json!({ "kind": "snapshot", "snapshot": snap })]
                }
            } else {
                vec![json!({ "kind": "snapshot", "snapshot": snap })]
            };

            let high_water = after_sequence
                .map(|c| c.max(snap_seq))
                .unwrap_or(snap_seq);

            let handle = tokio::spawn(async move {
                for item in initial_items {
                    if out_tx.send(encode_chunk(&request_id, item)).await.is_err() {
                        return;
                    }
                }
                let mut last_seq = high_water;
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            let matches = ev["aggregateId"].as_str() == Some(thread_id.as_str())
                                || ev.pointer("/payload/threadId").and_then(Value::as_str)
                                    == Some(thread_id.as_str());
                            if !matches {
                                continue;
                            }
                            let seq = ev["sequence"].as_i64().unwrap_or(0);
                            if seq > 0 && seq <= last_seq {
                                continue;
                            }
                            if seq > last_seq {
                                last_seq = seq;
                            }
                            if out_tx
                                .send(encode_chunk(
                                    &request_id,
                                    json!({ "kind": "event", "event": ev }),
                                ))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            RpcOutcome::Stream(handle)
        }
        "orchestration.unsubscribeShell" | "orchestration.unsubscribeThread" => {
            RpcOutcome::Unary(Ok(Value::Null))
        }
        "orchestration.importThread" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let external_id = payload
                .get("externalId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match (thread_id, external_id) {
                (Some(tid), Some(ext)) => {
                    if let Some(db) = &state.db {
                        let _ = db.lock().unwrap().upsert_provider_session_runtime(
                            tid,
                            "claudeAgent",
                            Some("claudeAgent"),
                            "full-access",
                            "stopped",
                            Some(&json!({ "sessionId": ext }).to_string()),
                            None,
                            &now_iso(),
                        );
                    }
                    RpcOutcome::Unary(Ok(json!({ "threadId": tid })))
                }
                _ => RpcOutcome::Unary(Err(RpcError::with_code(
                    "threadId and externalId are required",
                    "INVALID_INPUT",
                ))),
            }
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
                .map(|provider| json!({ "provider": provider, "error": Value::Null }))
                .collect();
            RpcOutcome::Unary(Ok(json!({
                "projects": [],
                "sources": sources,
            })))
        }
        "orchestration.importProject" => {
            let res = (|| {
                let project_key = payload
                    .get("projectKey")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("imported");
                let workspace_root = payload
                    .get("workspaceRoot")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(project_key);
                let space_id = payload
                    .get("spaceId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let now = now_iso();
                let db = state
                    .db
                    .as_ref()
                    .ok_or_else(|| RpcError::new("Database unavailable"))?;
                let guard = db
                    .lock()
                    .map_err(|_| RpcError::new("Database lock poisoned"))?;
                let existing = guard
                    .list_projects_json()
                    .ok()
                    .and_then(|list| {
                        list.into_iter().find(|p| {
                            p["workspaceRoot"].as_str() == Some(workspace_root)
                        })
                    });
                let (project_id, status) = if let Some(p) = existing {
                    (
                        p["id"]
                            .as_str()
                            .unwrap_or("imported")
                            .to_string(),
                        "already-present",
                    )
                } else {
                    let pid = payload
                        .get("projectId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("proj-{}", Uuid::new_v4()));
                    let title = Path::new(workspace_root)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(project_key);
                    let _ = guard.upsert_project(
                        &pid,
                        "project",
                        title,
                        workspace_root,
                        None,
                        "[]",
                        false,
                        space_id,
                        &now,
                        &now,
                    );
                    if let Ok(Some(proj_json)) = guard.get_project_json(&pid) {
                        let _ = state.events.orchestration_shell.send(json!({
                            "kind": "project-upserted",
                            "project": proj_json,
                        }));
                    }
                    (pid, "project-linked")
                };
                Ok(json!({
                    "projectId": project_id,
                    "threadId": Value::Null,
                    "status": status,
                }))
            })();
            RpcOutcome::Unary(res)
        }
        "orchestration.loadProjectImportHistory" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cursor_idx = payload
                .get("cursor")
                .and_then(Value::as_str)
                .and_then(|c| c.parse::<usize>().ok());
            let mut all_msgs: Vec<Value> = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_thread_messages_json(thread_id).ok())
                .unwrap_or_default();
            all_msgs.retain(|m| matches!(m["role"].as_str(), Some("user" | "assistant")));
            let page_size = 40usize;
            let (messages, next_cursor) = match cursor_idx {
                Some(offset) if offset < all_msgs.len() => {
                    let end = (offset + page_size).min(all_msgs.len());
                    let next = if end < all_msgs.len() {
                        Value::String(end.to_string())
                    } else {
                        Value::Null
                    };
                    let slice: Vec<Value> = all_msgs[offset..end]
                        .iter()
                        .map(|m| {
                            json!({
                                "messageId": m["id"],
                                "role": m["role"],
                                "text": m["text"],
                                "createdAt": m["createdAt"],
                                "updatedAt": m["updatedAt"],
                            })
                        })
                        .collect();
                    (slice, next)
                }
                _ => (Vec::new(), Value::Null),
            };
            RpcOutcome::Unary(Ok(json!({
                "nextCursor": next_cursor,
                "messages": messages,
            })))
        }
        "orchestration.listProviderDeliveryBlockers" => {
            let mut blockers: Vec<Value> = Vec::new();
            if let Some(db_mutex) = &state.db {
                if let Ok(db) = db_mutex.lock() {
                    if let Ok(raw) = db.query_stats_raw_data() {
                        for turn in raw.turns {
                            if turn.state == "error" {
                                blockers.push(json!({
                                    "threadId": turn.thread_id,
                                    "turnId": turn.turn_id,
                                    "state": turn.state,
                                    "requestedAt": turn.requested_at,
                                }));
                            }
                        }
                    }
                }
            }
            RpcOutcome::Unary(Ok(Value::Array(blockers)))
        }
        "orchestration.reconcileProviderDelivery" => {
            let event_seq = payload
                .get("eventSequence")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let outcome = payload
                .get("outcome")
                .and_then(Value::as_str)
                .unwrap_or("accepted");
            let state_str = match outcome {
                "safe_retry" => "retry",
                "abandon" => "dead",
                _ => "succeeded",
            };
            RpcOutcome::Unary(Ok(json!({
                "eventSequence": event_seq,
                "threadId": thread_id,
                "outcome": outcome,
                "state": state_str,
                "reconciledAt": now_iso(),
            })))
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
            let existing: HashSet<String> = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_threads(None).ok())
                .map(|threads| threads.into_iter().map(|t| t.thread_id).collect())
                .unwrap_or_default();
            let recorded: Vec<String> = requested
                .into_iter()
                .filter(|id| existing.contains(id))
                .collect();
            for tid in &recorded {
                cancel_active_turn(&state, tid).await;
            }
            RpcOutcome::Unary(Ok(json!({
                "recordedThreadIds": recorded,
                "recordedAt": now_iso(),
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

// ---------------------------------------------------------------------------
// Real Streaming Provider Execution (Claude, Antigravity `agy`, Codex, CLIs)
// ---------------------------------------------------------------------------

struct LiveTurnRequest {
    state: Arc<AppState>,
    thread_id: String,
    turn_id: String,
    command_id: Option<String>,
    model_selection: Value,
    runtime_mode: String,
    interaction_mode: String,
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

fn resolve_configured_binary(state: &AppState, provider: &str, instance_id: &str) -> Option<(PathBuf, String)> {
    let settings = load_settings(state);
    let inst_bin = settings
        .pointer(&format!("/providerInstances/{instance_id}/config/binaryPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let prov_bin = settings
        .pointer(&format!("/providers/{provider}/binaryPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let kind: Option<saint_contracts::ProviderKind> = serde_json::from_value(json!(provider)).ok();
    let default_bin = kind.map(default_binary_for_provider).unwrap_or(provider);
    let requested = inst_bin.or(prov_bin).unwrap_or(default_bin);

    resolve_binary_path(requested)
        .or_else(|| {
            if provider == "antigravity" && requested == "agy" {
                resolve_binary_path("antigravity")
            } else {
                None
            }
        })
        .map(|p| (p, default_bin.to_string()))
}

fn load_persisted_resume_id(state: &AppState, thread_id: &str, provider: &str) -> Option<String> {
    if provider == "claudeAgent" {
        if let Ok(map) = state.claude_sessions.lock() {
            if let Some(sid) = map.get(thread_id) {
                if !sid.is_empty() {
                    return Some(sid.clone());
                }
            }
        }
    }
    let db = state.db.as_ref()?.lock().ok()?;
    let (stored_provider, cursor) = db.get_provider_session_binding(thread_id).ok()??;
    if stored_provider != provider {
        return None;
    }
    if let Some(s) = cursor.as_str().filter(|s| !s.trim().is_empty()) {
        return Some(s.to_string());
    }
    cursor
        .get("sessionId")
        .or_else(|| cursor.get("conversationId"))
        .or_else(|| cursor.get("threadId"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string)
}

fn save_persisted_resume_id(
    state: &AppState,
    thread_id: &str,
    provider: &str,
    instance_id: &str,
    runtime_mode: &str,
    session_id: &str,
) {
    if session_id.trim().is_empty() {
        return;
    }
    if provider == "claudeAgent" {
        if let Ok(mut map) = state.claude_sessions.lock() {
            map.insert(thread_id.to_string(), session_id.to_string());
        }
    }
    if let Some(db) = &state.db {
        let cursor = match provider {
            "antigravity" => json!({ "conversationId": session_id }),
            "codex" => json!({ "threadId": session_id }),
            _ => json!({ "sessionId": session_id }),
        };
        if let Ok(guard) = db.lock() {
            let _ = guard.upsert_provider_session_runtime(
                thread_id,
                provider,
                Some(instance_id),
                runtime_mode,
                "running",
                Some(&cursor.to_string()),
                None,
                &now_iso(),
            );
        }
    }
}

fn emit_activity(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    tone: &str,
    kind: &str,
    summary: &str,
    payload_val: Value,
) {
    let act_id = format!("act-{}", Uuid::new_v4());
    let created_at = now_iso();
    if let Some(db) = &state.db {
        if let Ok(guard) = db.lock() {
            let _ = guard.insert_thread_activity(
                &act_id,
                thread_id,
                Some(turn_id),
                tone,
                kind,
                summary,
                &payload_val.to_string(),
                None,
                &created_at,
            );
        }
    }
    emit_domain_event(
        state,
        "thread",
        thread_id,
        "thread.activity-appended",
        None,
        json!({
            "threadId": thread_id,
            "activity": {
                "id": act_id,
                "tone": tone,
                "kind": kind,
                "summary": summary,
                "payload": payload_val,
                "turnId": turn_id,
                "createdAt": created_at,
            }
        }),
    );
}

fn resolve_antigravity_cli_model_label(model: &str, effort: Option<&str>) -> String {
    saint_providers::generic_cli::resolve_antigravity_cli_model_label(model, effort)
}

struct FastToolsMcpTurnConfig {
    url: String,
    token: String,
    temp_config_path: Option<PathBuf>,
}

impl Drop for FastToolsMcpTurnConfig {
    fn drop(&mut self) {
        if let Some(path) = self.temp_config_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn prepare_fast_tools_mcp_config(
    provider: &str,
    port: u16,
    token: &str,
    cwd: Option<&str>,
) -> Option<FastToolsMcpTurnConfig> {
    if port == 0 || token.is_empty() {
        return None;
    }
    let base = format!("http://127.0.0.1:{port}/api/mcp/fast-tools");
    let url = match cwd.filter(|s| !s.trim().is_empty()) {
        Some(dir) => reqwest::Url::parse_with_params(&base, &[("cwd", dir)])
            .map(|u| u.to_string())
            .unwrap_or(base),
        None => base,
    };
    let temp_config_path = if provider == "claudeAgent" {
        let path = std::env::temp_dir()
            .join(format!("saint-fast-tools-mcp-{}.json", Uuid::new_v4()));
        let cfg = json!({
            "mcpServers": {
                "saint-fast-tools": {
                    "type": "http",
                    "url": url,
                    "headers": {
                        "Authorization": format!("Bearer {token}")
                    }
                }
            }
        });
        std::fs::write(&path, cfg.to_string()).ok().map(|_| path)
    } else {
        None
    };
    Some(FastToolsMcpTurnConfig {
        url,
        token: token.to_string(),
        temp_config_path,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_provider_command(
    bin_path: &Path,
    provider: &str,
    model: Option<&str>,
    effort: Option<&str>,
    runtime_mode: &str,
    interaction_mode: &str,
    resume_id: Option<&str>,
    prompt: &str,
    settings: &Value,
    home_dir: &Path,
    fast_tools_mcp: Option<&FastToolsMcpTurnConfig>,
) -> Command {
    let mut cmd = {
        #[cfg(windows)]
        {
            let lower = bin_path.to_string_lossy().to_ascii_lowercase();
            let mut c = if lower.ends_with(".cmd") || lower.ends_with(".bat") {
                let mut shell = Command::new("cmd");
                shell.args(["/C", &bin_path.to_string_lossy()]);
                shell
            } else {
                Command::new(bin_path)
            };
            c.creation_flags(0x0800_0000);
            c
        }
        #[cfg(not(windows))]
        {
            Command::new(bin_path)
        }
    };

    cmd.env_remove("CLAUDECODE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let effective_prompt = if provider == "claudeAgent" && effort == Some("ultrathink") {
        format!("ultrathink\n\n{prompt}")
    } else {
        prompt.to_string()
    };

    match provider {
        "claudeAgent" => {
            if let Some(hp) = settings
                .pointer("/providers/claudeAgent/homePath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let expanded = if let Some(rest) = hp.strip_prefix("~/") {
                    home_dir.join(rest)
                } else {
                    PathBuf::from(hp)
                };
                cmd.env("CLAUDE_CONFIG_DIR", expanded);
            }
            cmd.args([
                "-p",
                &effective_prompt,
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
            ]);
            if let Some(sid) = resume_id {
                cmd.args(["--resume", sid]);
            }
            if let Some(m) = model.filter(|m| !m.is_empty() && *m != "default" && *m != "auto") {
                cmd.args(["--model", m]);
            }
            if let Some(eff) =
                effort.filter(|e| matches!(*e, "low" | "medium" | "high" | "xhigh" | "max"))
            {
                cmd.args(["--effort", eff]);
            }
            if interaction_mode == "plan" {
                cmd.args(["--permission-mode", "plan"]);
            } else if runtime_mode == "full-access" {
                cmd.arg("--dangerously-skip-permissions");
            } else if runtime_mode == "auto" {
                cmd.args(["--permission-mode", "acceptEdits"]);
            }
            if let Some(mcp) = fast_tools_mcp {
                if let Some(cfg_path) = &mcp.temp_config_path {
                    cmd.args(["--mcp-config", &cfg_path.to_string_lossy()]);
                }
            }
            if let Some(extra_args) = settings
                .pointer("/providers/claudeAgent/launchArgs")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                for tok in extra_args.split_whitespace() {
                    cmd.arg(tok);
                }
            }
        }
        "antigravity" => {
            if let Some(cid) = resume_id {
                cmd.args(["--conversation", cid]);
            } else {
                cmd.arg("--new-project");
            }
            if interaction_mode == "plan" {
                cmd.args(["--mode", "plan"]);
            } else {
                cmd.arg("--dangerously-skip-permissions");
            }
            if let Some(m) = model.filter(|m| !m.is_empty() && *m != "default" && *m != "auto") {
                let cli_model = resolve_antigravity_cli_model_label(m, effort);
                cmd.args(["--model", &cli_model]);
            }
            cmd.args(["--output-format", "stream-json", "-p", &effective_prompt]);
        }
        "codex" => {
            if let Some(hp) = settings
                .pointer("/providers/codex/homePath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let expanded = if let Some(rest) = hp.strip_prefix("~/") {
                    home_dir.join(rest)
                } else {
                    PathBuf::from(hp)
                };
                cmd.env("CODEX_HOME", expanded);
            }
            cmd.arg("exec");
            if let Some(sid) = resume_id {
                cmd.args(["resume", sid]);
            }
            cmd.args(["--json", "--skip-git-repo-check"]);
            if let Some(m) = model.filter(|m| !m.is_empty() && *m != "default" && *m != "auto") {
                cmd.args(["--model", m]);
            }
            if let Some(eff) = effort.filter(|e| !e.is_empty() && *e != "auto") {
                cmd.args(["-c", &format!("model_reasoning_effort={eff}")]);
            }
            if let Some(mcp) = fast_tools_mcp {
                cmd.args([
                    "-c",
                    &format!(
                        "mcp_servers.saint_fast_tools.url={}",
                        serde_json::to_string(&mcp.url).unwrap_or_default()
                    ),
                    "-c",
                    "mcp_servers.saint_fast_tools.bearer_token_env_var=\"SAINT_FAST_TOOLS_MCP_TOKEN\"",
                ]);
                cmd.env("SAINT_FAST_TOOLS_MCP_TOKEN", &mcp.token);
            }
            if runtime_mode == "full-access" {
                cmd.arg("--dangerously-bypass-approvals-and-sandbox");
            } else if runtime_mode == "auto" {
                cmd.arg("--full-auto");
            }
            cmd.arg(&effective_prompt);
        }
        "cursor" => {
            cmd.args(["--print", "--output-format", "stream-json"]);
            if let Some(m) = model.filter(|m| !m.is_empty() && *m != "default" && *m != "auto") {
                cmd.args(["--model", m]);
            }
            cmd.arg(&effective_prompt);
        }
        "opencode" => {
            cmd.arg("run");
            if let Some(m) = model.filter(|m| !m.is_empty() && *m != "default" && *m != "auto") {
                cmd.args(["--model", m]);
            }
            if let Some(v) = effort.filter(|e| !e.is_empty() && *e != "auto") {
                cmd.args(["--variant", v]);
            }
            cmd.arg(&effective_prompt);
        }
        _ => {
            if let Some(m) = model.filter(|m| !m.is_empty() && *m != "default" && *m != "auto") {
                cmd.args(["--model", m]);
            }
            cmd.arg(&effective_prompt);
        }
    }

    cmd
}

async fn run_live_provider_turn(req: LiveTurnRequest) {
    let provider = req
        .model_selection
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("claudeAgent")
        .to_string();
    let instance_id = req
        .model_selection
        .get("instanceId")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| provider.clone());
    let model = req
        .model_selection
        .get("model")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let effort = req
        .model_selection
        .get("options")
        .and_then(Value::as_object)
        .and_then(|opts| {
            opts.get("effort")
                .or_else(|| opts.get("reasoningEffort"))
                .or_else(|| opts.get("thinkingLevel"))
                .or_else(|| opts.get("variant"))
                .and_then(Value::as_str)
        })
        .map(ToString::to_string);

    let Some((bin_path, _default_bin)) = resolve_configured_binary(&req.state, &provider, &instance_id)
    else {
        let err_msg = format!(
            "Provider CLI for '{provider}' is not installed or not found on PATH."
        );
        emit_activity(
            &req.state,
            &req.thread_id,
            &req.turn_id,
            "error",
            "runtime.error",
            &err_msg,
            json!({ "provider": provider }),
        );
        settle_thread_session(
            &req.state,
            &req.thread_id,
            "error",
            Some(&provider),
            Some(&instance_id),
            Some(&req.runtime_mode),
            Some(&err_msg),
        );
        return;
    };

    let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
    {
        let mut cancels = req.state.active_turn_cancels.lock().await;
        if let Some(prev) = cancels.insert(req.thread_id.clone(), cancel_tx) {
            let _ = prev.send(());
        }
    }

    let settings = load_settings(&req.state);
    let mut current_resume_id = load_persisted_resume_id(&req.state, &req.thread_id, &provider);

    let assistant_msg_id = format!("msg-{}", Uuid::new_v4());
    let assistant_created_at = now_iso();
    let mut accumulated_text = String::new();
    let mut final_result_text: Option<String> = None;
    let mut stream_error: Option<String> = None;
    let mut interrupted = false;
    let mut emitted_streaming_delta = false;
    let mut observed_resume_id: Option<String> = None;
    let mut exit_status: std::io::Result<std::process::ExitStatus> =
        Err(std::io::Error::other("provider turn did not run"));
    let mut stderr_text = String::new();

    let emit_delta = |state: &AppState,
                      thread_id: &str,
                      turn_id: &str,
                      msg_id: &str,
                      created_at: &str,
                      delta: &str,
                      full_so_far: &str| {
        if delta.is_empty() {
            return;
        }
        let updated = now_iso();
        if let Some(db) = &state.db {
            if let Ok(guard) = db.lock() {
                let _ = guard.upsert_thread_message_full(
                    thread_id,
                    msg_id,
                    Some(turn_id),
                    "assistant",
                    full_so_far,
                    true,
                    None,
                    None,
                    None,
                    "native",
                    None,
                    None,
                    created_at,
                    &updated,
                );
            }
        }
        emit_domain_event(
            state,
            "thread",
            thread_id,
            "thread.message-sent",
            None,
            json!({
                "threadId": thread_id,
                "messageId": msg_id,
                "role": "assistant",
                "text": delta,
                "turnId": turn_id,
                "streaming": true,
                "source": "native",
                "createdAt": created_at,
                "updatedAt": updated,
            }),
        );
    };

    for attempt in 0..2 {
        accumulated_text.clear();
        final_result_text = None;
        stream_error = None;
        observed_resume_id = None;
        emitted_streaming_delta = false;

        let fast_tools_mcp = prepare_fast_tools_mcp_config(
            &provider,
            req.state.config.port,
            &req.state.fast_tools_mcp_token,
            req.cwd.as_deref(),
        );
        let mut cmd = build_provider_command(
            &bin_path,
            &provider,
            model.as_deref(),
            effort.as_deref(),
            &req.runtime_mode,
            &req.interaction_mode,
            current_resume_id.as_deref(),
            &req.prompt,
            &settings,
            &req.state.config.home_dir,
            fast_tools_mcp.as_ref(),
        );
        if let Some(mcp) = &fast_tools_mcp {
            cmd.env("SAINT_FAST_TOOLS_MCP_URL", &mcp.url)
                .env("SAINT_FAST_TOOLS_MCP_TOKEN", &mcp.token);
        }
        if let Some(ref cwd) = req.cwd {
            if Path::new(cwd).is_dir() {
                cmd.current_dir(cwd);
            }
        }
        // Inject active GitLab auth & loopback shim env so provider tool calls can authenticate seamlessly.
        for (k, v) in req.state.gitlab_auth.child_env_for_scope(None).await {
            cmd.env(k, v);
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                req.state.active_turn_cancels.lock().await.remove(&req.thread_id);
                let err_msg =
                    format!("Failed to start {provider} ({}): {err}", bin_path.display());
                emit_activity(
                    &req.state,
                    &req.thread_id,
                    &req.turn_id,
                    "error",
                    "runtime.error",
                    &err_msg,
                    json!({ "provider": provider }),
                );
                settle_thread_session(
                    &req.state,
                    &req.thread_id,
                    "error",
                    Some(&provider),
                    Some(&instance_id),
                    Some(&req.runtime_mode),
                    Some(&err_msg),
                );
                return;
            }
        };

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        // Collect stderr concurrently so pipe buffers never deadlock.
        let stderr_task = tokio::spawn(async move {
            let mut buf = String::new();
            if let Some(err_stream) = stderr {
                let mut lines = BufReader::new(err_stream).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if buf.len() < 16_384 {
                        buf.push_str(&line);
                        buf.push('\n');
                    }
                }
            }
            buf
        });

        if let Some(out_stream) = stdout {
            let mut lines = BufReader::new(out_stream).lines();
            loop {
                tokio::select! {
                    _ = &mut cancel_rx => {
                        interrupted = true;
                        let _ = child.kill().await;
                        break;
                    }
                    next_line = lines.next_line() => {
                        match next_line {
                            Ok(Some(line)) => {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                                    match provider.as_str() {
                                        "claudeAgent" => {
                                            if let Some(sid) = val.get("session_id").and_then(Value::as_str) {
                                                if !sid.trim().is_empty() {
                                                    observed_resume_id = Some(sid.to_string());
                                                }
                                            }
                                            let ev_type = val.get("type").and_then(Value::as_str).unwrap_or("");
                                            match ev_type {
                                                "stream_event" => {
                                                    let inner = val.get("event");
                                                    let inner_type = inner.and_then(|e| e.get("type")).and_then(Value::as_str).unwrap_or("");
                                                    if inner_type == "content_block_delta" {
                                                        let delta_obj = inner.and_then(|e| e.get("delta"));
                                                        if delta_obj.and_then(|d| d.get("type")).and_then(Value::as_str) == Some("text_delta") {
                                                            if let Some(txt) = delta_obj.and_then(|d| d.get("text")).and_then(Value::as_str) {
                                                                accumulated_text.push_str(txt);
                                                                emitted_streaming_delta = true;
                                                                emit_delta(
                                                                    &req.state,
                                                                    &req.thread_id,
                                                                    &req.turn_id,
                                                                    &assistant_msg_id,
                                                                    &assistant_created_at,
                                                                    txt,
                                                                    &accumulated_text,
                                                                );
                                                            }
                                                        }
                                                    }
                                                }
                                                "assistant" => {
                                                    if let Some(blocks) = val.pointer("/message/content").and_then(Value::as_array) {
                                                        for blk in blocks {
                                                            let btype = blk.get("type").and_then(Value::as_str).unwrap_or("");
                                                            if btype == "tool_use" {
                                                                let tool_name = blk.get("name").and_then(Value::as_str).unwrap_or("tool");
                                                                let input = blk.get("input").cloned().unwrap_or_else(|| json!({}));
                                                                let summary = summarize_tool_use(tool_name, &input);
                                                                emit_activity(
                                                                    &req.state,
                                                                    &req.thread_id,
                                                                    &req.turn_id,
                                                                    "tool",
                                                                    "tool.started",
                                                                    &summary,
                                                                    json!({
                                                                        "toolName": tool_name,
                                                                        "input": input,
                                                                        "toolUseId": blk.get("id").and_then(Value::as_str),
                                                                    }),
                                                                );
                                                            } else if btype == "text" && !emitted_streaming_delta {
                                                                if let Some(txt) = blk.get("text").and_then(Value::as_str) {
                                                                    if !txt.is_empty() && !accumulated_text.ends_with(txt) {
                                                                        accumulated_text.push_str(txt);
                                                                        emit_delta(
                                                                            &req.state,
                                                                            &req.thread_id,
                                                                            &req.turn_id,
                                                                            &assistant_msg_id,
                                                                            &assistant_created_at,
                                                                            txt,
                                                                            &accumulated_text,
                                                                        );
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                                "result" => {
                                                    if val.get("is_error").and_then(Value::as_bool) == Some(true) {
                                                        let msg = val
                                                            .get("result")
                                                            .and_then(Value::as_str)
                                                            .filter(|s| !s.trim().is_empty())
                                                            .map(ToString::to_string)
                                                            .or_else(|| {
                                                                val.get("errors")
                                                                    .and_then(Value::as_array)
                                                                    .map(|arr| {
                                                                        arr.iter()
                                                                            .filter_map(Value::as_str)
                                                                            .collect::<Vec<_>>()
                                                                            .join("; ")
                                                                    })
                                                                    .filter(|s| !s.trim().is_empty())
                                                            })
                                                            .or_else(|| {
                                                                val.get("error")
                                                                    .and_then(Value::as_str)
                                                                    .filter(|s| !s.trim().is_empty())
                                                                    .map(ToString::to_string)
                                                            })
                                                            .unwrap_or_else(|| "Claude turn failed.".to_string());
                                                        stream_error = Some(msg);
                                                    } else if let Some(res) = val.get("result").and_then(Value::as_str) {
                                                        if !res.trim().is_empty() {
                                                            final_result_text = Some(res.to_string());
                                                        }
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                        "antigravity" => {
                                            let ev_name = val.get("event").and_then(Value::as_str).unwrap_or("");
                                            if let Some(cid) = val
                                                .pointer("/step_update/conversation_id")
                                                .or_else(|| val.pointer("/result/conversation_id"))
                                                .or_else(|| val.get("conversation_id"))
                                                .and_then(Value::as_str)
                                            {
                                                if !cid.trim().is_empty() {
                                                    observed_resume_id = Some(cid.to_string());
                                                }
                                            }
                                            match ev_name {
                                                "step_update" => {
                                                    let su = val.get("step_update");
                                                    let stype = su.and_then(|s| s.get("step_type")).and_then(Value::as_str).unwrap_or("");
                                                    if stype == "agent_response" || stype.is_empty() {
                                                        if let Some(delta) = su.and_then(|s| s.get("text_delta")).and_then(Value::as_str) {
                                                            if !delta.is_empty() {
                                                                accumulated_text.push_str(delta);
                                                                emitted_streaming_delta = true;
                                                                emit_delta(
                                                                    &req.state,
                                                                    &req.thread_id,
                                                                    &req.turn_id,
                                                                    &assistant_msg_id,
                                                                    &assistant_created_at,
                                                                    delta,
                                                                    &accumulated_text,
                                                                );
                                                            }
                                                        }
                                                    }
                                                }
                                                "result" => {
                                                    let res_obj = val.get("result");
                                                    let status = res_obj.and_then(|r| r.get("status")).and_then(Value::as_str).unwrap_or("");
                                                    if let Some(resp_txt) = res_obj.and_then(|r| r.get("response")).and_then(Value::as_str) {
                                                        if !resp_txt.trim().is_empty() {
                                                            final_result_text = Some(resp_txt.to_string());
                                                        }
                                                    }
                                                    if status == "CANCELED" || status == "INTERRUPTED" {
                                                        interrupted = true;
                                                    } else if status == "ERROR" {
                                                        stream_error = Some(
                                                            res_obj
                                                                .and_then(|r| r.get("error"))
                                                                .and_then(Value::as_str)
                                                                .unwrap_or("Antigravity turn failed.")
                                                                .to_string(),
                                                        );
                                                    }
                                                }
                                                "error" => {
                                                    stream_error = Some(
                                                        val.get("message")
                                                            .and_then(Value::as_str)
                                                            .unwrap_or("Antigravity stream failed.")
                                                            .to_string(),
                                                    );
                                                }
                                                _ => {}
                                            }
                                        }
                                        "codex" => {
                                            let ev_type = val.get("type").and_then(Value::as_str).unwrap_or("");
                                            if ev_type == "thread.started" {
                                                if let Some(tid) = val.get("thread_id").and_then(Value::as_str) {
                                                    if !tid.trim().is_empty() {
                                                        observed_resume_id = Some(tid.to_string());
                                                    }
                                                }
                                            } else if ev_type == "item.completed" || ev_type == "item.updated" {
                                                if let Some(item) = val.get("item") {
                                                    let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                                                    if itype == "agent_message" {
                                                        if let Some(txt) = item.get("text").and_then(Value::as_str) {
                                                            if txt.starts_with(&accumulated_text) && txt.len() > accumulated_text.len() {
                                                                let delta = &txt[accumulated_text.len()..];
                                                                let delta_owned = delta.to_string();
                                                                accumulated_text = txt.to_string();
                                                                emitted_streaming_delta = true;
                                                                emit_delta(
                                                                    &req.state,
                                                                    &req.thread_id,
                                                                    &req.turn_id,
                                                                    &assistant_msg_id,
                                                                    &assistant_created_at,
                                                                    &delta_owned,
                                                                    &accumulated_text,
                                                                );
                                                            } else if !txt.is_empty() {
                                                                final_result_text = Some(txt.to_string());
                                                            }
                                                        }
                                                    } else if itype == "command_execution" {
                                                        let cmd_txt = item.get("command").and_then(Value::as_str).unwrap_or("command");
                                                        emit_activity(
                                                            &req.state,
                                                            &req.thread_id,
                                                            &req.turn_id,
                                                            "tool",
                                                            if ev_type == "item.completed" { "tool.completed" } else { "tool.started" },
                                                            &format!("Ran {cmd_txt}"),
                                                            item.clone(),
                                                        );
                                                    }
                                                }
                                            } else if ev_type == "error" || ev_type == "turn.failed" {
                                                let msg = val
                                                    .pointer("/error/message")
                                                    .or_else(|| val.get("message"))
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("Codex turn failed.");
                                                stream_error = Some(msg.to_string());
                                            }
                                        }
                                        _ => {
                                            if let Some(txt) = val
                                                .get("delta")
                                                .or_else(|| val.get("text"))
                                                .or_else(|| val.get("result"))
                                                .or_else(|| val.get("content"))
                                                .and_then(Value::as_str)
                                            {
                                                accumulated_text.push_str(txt);
                                                emitted_streaming_delta = true;
                                                emit_delta(
                                                    &req.state,
                                                    &req.thread_id,
                                                    &req.turn_id,
                                                    &assistant_msg_id,
                                                    &assistant_created_at,
                                                    txt,
                                                    &accumulated_text,
                                                );
                                            }
                                        }
                                    }
                                } else {
                                    // Plain text fallback (for non-JSON CLIs)
                                    let chunk = format!("{line}\n");
                                    accumulated_text.push_str(&chunk);
                                    emitted_streaming_delta = true;
                                    emit_delta(
                                        &req.state,
                                        &req.thread_id,
                                        &req.turn_id,
                                        &assistant_msg_id,
                                        &assistant_created_at,
                                        &chunk,
                                        &accumulated_text,
                                    );
                                }
                            }
                            Ok(None) | Err(_) => break,
                        }
                    }
                }
            }
        }

        exit_status = child.wait().await;
        stderr_text = stderr_task.await.unwrap_or_default();

        // Self-heal stale/unpersisted resume IDs (e.g., if turn 1 was interrupted before the CLI
        // saved a session file): clear the stale cursor and retry once as a fresh session.
        let failed_before_output = !interrupted
            && accumulated_text.trim().is_empty()
            && final_result_text.is_none()
            && (stream_error.is_some()
                || exit_status.as_ref().map_or(true, |st| !st.success()));
        if attempt == 0 && current_resume_id.is_some() && failed_before_output {
            if provider == "claudeAgent" {
                if let Ok(mut map) = req.state.claude_sessions.lock() {
                    map.remove(&req.thread_id);
                }
            }
            if let Some(db) = &req.state.db {
                if let Ok(guard) = db.lock() {
                    let _ = guard.clear_provider_session_runtime(&req.thread_id);
                }
            }
            current_resume_id = None;
            continue;
        }
        break;
    }

    req.state.active_turn_cancels.lock().await.remove(&req.thread_id);

    let final_text = if !accumulated_text.trim().is_empty() {
        accumulated_text.clone()
    } else if let Some(ref res) = final_result_text {
        res.clone()
    } else {
        String::new()
    };

    let (session_status, turn_state, last_error) = if interrupted {
        ("interrupted", "interrupted", None)
    } else if let Some(err_msg) = stream_error {
        ("error", "error", Some(err_msg))
    } else {
        match exit_status {
            Ok(st) if st.success() || !final_text.trim().is_empty() => ("ready", "completed", None),
            Ok(st) => {
                let detail = stderr_text.trim();
                let msg = if !detail.is_empty() {
                    format!("{provider} exited with error: {detail}")
                } else {
                    format!("{provider} exited with status {:?}", st.code())
                };
                ("error", "error", Some(msg))
            }
            Err(e) => ("error", "error", Some(format!("Provider process error: {e}"))),
        }
    };

    // Only persist a newly observed session/conversation ID once the turn actually succeeded or
    // produced output so an interrupted first turn never poisons subsequent turns with a dead `--resume`.
    if let Some(ref sid) = observed_resume_id {
        if turn_state == "completed" || !final_text.trim().is_empty() {
            save_persisted_resume_id(
                &req.state,
                &req.thread_id,
                &provider,
                &instance_id,
                &req.runtime_mode,
                sid,
            );
        }
    }

    let completed_at = now_iso();
    let has_assistant_msg = !final_text.is_empty() || emitted_streaming_delta;
    if has_assistant_msg {
        if let Some(db) = &req.state.db {
            if let Ok(guard) = db.lock() {
                let _ = guard.upsert_thread_message_full(
                    &req.thread_id,
                    &assistant_msg_id,
                    Some(&req.turn_id),
                    "assistant",
                    &final_text,
                    false,
                    None,
                    None,
                    None,
                    "native",
                    None,
                    None,
                    &assistant_created_at,
                    &completed_at,
                );
            }
        }
        emit_domain_event(
            &req.state,
            "thread",
            &req.thread_id,
            "thread.message-sent",
            req.command_id.as_deref(),
            json!({
                "threadId": req.thread_id,
                "messageId": assistant_msg_id,
                "role": "assistant",
                "text": final_text,
                "turnId": req.turn_id,
                "streaming": false,
                "source": "native",
                "createdAt": assistant_created_at,
                "updatedAt": completed_at,
            }),
        );
    }

    if let Some(ref err_msg) = last_error {
        emit_activity(
            &req.state,
            &req.thread_id,
            &req.turn_id,
            "error",
            "runtime.error",
            err_msg,
            json!({ "provider": provider }),
        );
    }

    // Persist turn completion + checkpoint summary so `latestTurn` & diff panel settle cleanly.
    let checkpoint_count = req
        .state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.list_thread_checkpoints_json(&req.thread_id).ok())
        .map(|v| v.len() as i64 + 1)
        .unwrap_or(1);
    let checkpoint_ref = format!("turn-{checkpoint_count}");
    let assistant_id_opt = has_assistant_msg.then_some(assistant_msg_id.as_str());

    if let Some(db) = &req.state.db {
        if let Ok(guard) = db.lock() {
            let _ = guard.upsert_projection_turn(
                &req.thread_id,
                &req.turn_id,
                None,
                assistant_id_opt,
                turn_state,
                &assistant_created_at,
                Some(&assistant_created_at),
                Some(&completed_at),
                if turn_state == "completed" {
                    Some(checkpoint_count)
                } else {
                    None
                },
                if turn_state == "completed" {
                    Some(checkpoint_ref.as_str())
                } else {
                    None
                },
                if turn_state == "completed" {
                    Some("ready")
                } else {
                    None
                },
                "[]",
            );
        }
    }

    if turn_state == "completed" {
        emit_domain_event(
            &req.state,
            "thread",
            &req.thread_id,
            "thread.turn-diff-completed",
            req.command_id.as_deref(),
            json!({
                "threadId": req.thread_id,
                "turnId": req.turn_id,
                "checkpointTurnCount": checkpoint_count,
                "checkpointRef": checkpoint_ref,
                "status": "ready",
                "files": [],
                "assistantMessageId": assistant_id_opt,
                "completedAt": completed_at,
            }),
        );
    }

    settle_thread_session(
        &req.state,
        &req.thread_id,
        session_status,
        Some(&provider),
        Some(&instance_id),
        Some(&req.runtime_mode),
        last_error.as_deref(),
    );
}

fn summarize_tool_use(tool_name: &str, input: &Value) -> String {
    if let Some(cmd) = input.get("command").and_then(Value::as_str) {
        let short: String = cmd.chars().take(80).collect();
        return format!("{tool_name}: {short}");
    }
    if let Some(path) = input
        .get("file_path")
        .or_else(|| input.get("path"))
        .and_then(Value::as_str)
    {
        return format!("{tool_name}: {path}");
    }
    if let Some(pattern) = input.get("pattern").and_then(Value::as_str) {
        return format!("{tool_name}: {pattern}");
    }
    format!("Using {tool_name}")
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

    let updated_at = now_iso();
    let seq = emit_domain_event(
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
    emit_shell_thread_upserted(state, thread_id, seq);
    Ok(json!({ "status": "renamed", "title": next_title }))
}

#[cfg(test)]
mod search_tests {
    use super::*;

    #[test]
    fn tokenizes_and_builds_excerpts() {
        assert_eq!(tokenize_thread_search_query("  Foo  bar foo "), vec!["foo", "bar"]);
        assert_eq!(
            build_thread_search_excerpt("short  text", "text", &["text".into()]),
            "short text"
        );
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
        let now = now_iso();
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
