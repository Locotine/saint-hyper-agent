//! Native RPC handlers for `orchestration.*` — event-sourced command dispatch,
//! projections backed by `saint-sqlite`, realtime broadcast subscriptions, and
//! live streaming turn execution across Claude, Antigravity (`agy`), Codex, and other CLIs.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{atomic::Ordering, Arc},
};

use chrono::Utc;
use saint_providers::generic_cli::{default_binary_for_provider, resolve_binary_path};
use saint_sqlite::NewOrchestrationEvent;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::{mpsc, oneshot},
};
use uuid::Uuid;

use crate::{
    async_questions, attachment_cleanup,
    provider_runtime::LiveMessage,
    rpc::{server_and_provider::load_settings, spawn_broadcast_stream, validate_effort_value},
    rpc_ws::{encode_chunk, RpcError, RpcOutcome},
    AppState,
};

mod acp;
mod batch_reply;
pub(crate) use shell_output::ShellOutputs;
pub(crate) use acp::OWN_ENV as ANTIGRAVITY_ENV;
pub(crate) mod opencode;
pub(crate) mod cache_review;
mod claude_compaction;
pub(super) mod effort_router;
mod first_turn_names;
pub mod idle_compaction;
pub mod goals;
mod history;
mod claude_hooks;
pub(crate) mod claude_inspect;
pub(crate) mod claude_live;
pub(crate) mod claude_login;
mod claude_requests;
#[cfg(all(test, unix))]
mod codex_requests_tests;
#[cfg(all(test, unix))]
mod opencode_tests;
#[cfg(all(test, unix))]
mod waiting_messages_tests;
mod project_folder;
mod provider_handoff;
mod stopped_calls;

pub(crate) mod client_thread_commands;
pub(crate) mod native_subagents;
mod checkpoint_revert;
pub mod startup_recovery;
pub mod thread_snooze;
mod turn_diff;
mod unanswered;
pub(crate) mod turn_tasks;
mod user_requests;
mod workspace_brief;
pub mod sidechat;
mod shell_output;
mod subagent_effort;
mod thread_archive;
pub(crate) mod thread_metadata;

/// A command of a client, with times that fit the ones the server writes. The clock of a phone can
/// be minutes off, and the answer would then stand above the message it belongs to.
fn on_server_time(mut command: Value) -> Value {
    let sends = matches!(
        command["type"].as_str(),
        Some("thread.turn.start" | "thread.turn.dispatch-queued" | "thread.message.edit-and-resend")
    );
    let now = now_iso();
    let time = |iso: &str| chrono::DateTime::parse_from_rfc3339(iso).ok();
    for field in ["createdAt", "updatedAt"] {
        if command[field].as_str().is_some_and(|sent| sends || time(sent) > time(&now)) {
            command[field] = json!(now);
        }
    }
    command
}

pub(crate) fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn snapshot_db(state: &AppState) -> Result<std::sync::MutexGuard<'_, saint_sqlite::SqliteStore>, RpcError> {
    state.db.as_ref().ok_or_else(|| RpcError::new("Snapshot database unavailable."))?
        .lock().map_err(|_| RpcError::new("Snapshot database lock poisoned."))
}

/// Reads a snapshot in one transaction on a connection of its own. The shared connection is
/// behind a lock that every other request needs, and a long thread takes a while to read.
fn read_snapshot<T>(
    state: &AppState,
    read: impl FnOnce(&saint_sqlite::SqliteStore) -> Result<T, RpcError>,
) -> Result<T, RpcError> {
    let own = state
        .db
        .as_ref()
        .and(state.db_path.as_deref())
        .and_then(|path| saint_sqlite::SqliteStore::open_read_only(path).ok());
    match own {
        Some(db) => {
            let _transaction = db
                .connection()
                .unchecked_transaction()
                .map_err(snapshot_error)?;
            read(&db)
        }
        // An in-memory database has only the shared connection.
        None => read(&*snapshot_db(state)?),
    }
}

/// Runs a snapshot read where it cannot hold up the other requests of the server.
async fn snapshot_off_thread<T: Send + 'static>(
    state: &Arc<AppState>,
    build: impl FnOnce(&AppState) -> Result<T, RpcError> + Send + 'static,
) -> Result<T, RpcError> {
    let state = state.clone();
    tokio::task::spawn_blocking(move || build(&state))
        .await
        .map_err(snapshot_error)?
}

fn snapshot_error(error: impl std::fmt::Display) -> RpcError {
    tracing::warn!(%error, "Failed to read orchestration snapshot");
    RpcError::new("Failed to read orchestration snapshot.")
}

pub(crate) fn build_snapshot(state: &AppState, shell: bool) -> Result<Value, RpcError> {
    read_snapshot(state, |db| snapshot_from(db, shell))
}

fn snapshot_from(db: &saint_sqlite::SqliteStore, shell: bool) -> Result<Value, RpcError> {
    let mut projects = db.list_projects_json().map_err(snapshot_error)?;
    let mut spaces = db.list_spaces_json().map_err(snapshot_error)?;
    let threads = if shell {
        projects = projects.into_iter().map(strip_deleted_at).collect();
        spaces = spaces.into_iter().map(strip_deleted_at).collect();
        db.list_threads_shell_json()
    } else {
        db.list_threads_json()
    }.map_err(snapshot_error)?;
    let seq = db.orchestration_max_sequence().map_err(snapshot_error)?.max(0);
    let mut snapshot = json!({ "snapshotSequence": seq, "updatedAt": now_iso() });
    if shell {
        let repair = projects.is_empty() && threads.is_empty()
            && db.has_live_project_event().map_err(snapshot_error)?;
        snapshot["requiresEmptyProjectShellRepair"] = Value::Bool(repair);
    }
    for (key, rows) in [("projects", projects), ("threads", threads), ("spaces", spaces)] {
        snapshot[key] = Value::Array(rows);
    }
    Ok(snapshot)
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

pub(crate) fn emit_shell_thread_upserted(state: &AppState, thread_id: &str, sequence: i64) {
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

pub(crate) fn emit_domain_event(
    state: &AppState,
    aggregate_kind: &str,
    stream_id: &str,
    event_type: &str,
    command_id: Option<&str>,
    payload: Value,
) -> i64 {
    emit_domain_event_with_metadata(
        state,
        aggregate_kind,
        stream_id,
        event_type,
        command_id,
        payload,
        json!({}),
    )
}

/// [`emit_domain_event`] with event metadata (for example the `requestId` the TypeScript
/// decider records on an appended activity).
pub(super) fn emit_domain_event_with_metadata(
    state: &AppState,
    aggregate_kind: &str,
    stream_id: &str,
    event_type: &str,
    command_id: Option<&str>,
    payload: Value,
    metadata: Value,
) -> i64 {
    emit_caused_domain_event(
        state,
        aggregate_kind,
        stream_id,
        event_type,
        command_id,
        payload,
        metadata,
        None,
    )
    .0
}

/// Appends and publishes one domain event caused by another (TypeScript
/// `causationEventId`), returning its sequence and event ID.
#[allow(clippy::too_many_arguments)]
fn emit_caused_domain_event(
    state: &AppState,
    aggregate_kind: &str,
    stream_id: &str,
    event_type: &str,
    command_id: Option<&str>,
    payload: Value,
    metadata: Value,
    causation_event_id: Option<&str>,
) -> (i64, String) {
    let occurred_at = now_iso();
    let event_id = Uuid::new_v4().to_string();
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
            causation_event_id: causation_event_id.map(ToString::to_string),
            correlation_id: command_id.map(ToString::to_string),
            actor_kind: "client".to_string(),
            payload_json: payload.to_string(),
            metadata_json: metadata.to_string(),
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
        "causationEventId": causation_event_id,
        "correlationId": command_id,
        "metadata": metadata,
        "payload": payload,
    });
    let _ = state.events.orchestration.send(envelope);
    (seq, event_id)
}

fn event_row_to_json(r: saint_sqlite::OrchestrationEventRow) -> Value {
    let mut payload =
        serde_json::from_str::<Value>(&r.payload_json).unwrap_or_else(|_| json!({}));
    let message_id = payload["messageId"].as_str().map(str::to_string);
    if let (Some(id), Some(attachments)) = (message_id, payload.get_mut("attachments")) {
        saint_sqlite::repo::with_selection_ids(attachments, &id);
    }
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
        "payload": payload,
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
        lower
            .windows(needle.len())
            .position(|w| w == needle.as_slice())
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
        if end < display.len() {
            SEARCH_ELLIPSIS
        } else {
            ""
        }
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
            .map_err(|error| {
                RpcError::new(format!("Failed to locate the thread transcript: {error}"))
            })?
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

fn build_thread_detail_snapshot(state: &AppState, thread_id: &str) -> Result<Value, RpcError> {
    read_snapshot(state, |db| {
        let Some(thread) = db
            .get_thread_client_json(thread_id)
            .map_err(snapshot_error)?
        else {
            return Ok(Value::Null);
        };
        let snapshot_seq = db
            .orchestration_max_sequence()
            .map_err(snapshot_error)?
            .max(0);
        let history_revision_seq = thread_history_revision_sequence(db, thread_id, snapshot_seq)?;
        let mut snapshot = json!({
            "snapshotSequence": snapshot_seq,
            "historyRevisionSequence": history_revision_seq,
        });
        // Moved in: inside `json!` the whole chat would be copied.
        snapshot["thread"] = thread;
        Ok(snapshot)
    })
}

/// The events a client at `cursor` misses, with the sequence they were read at. `None` when it
/// needs a snapshot instead: the thread is gone, the cursor is ahead of this journal (a restored
/// database), or the gap is too large to replay.
fn thread_gap_after(
    state: &AppState,
    thread_id: &str,
    cursor: i64,
) -> Result<Option<(i64, Vec<Value>)>, RpcError> {
    read_snapshot(state, |db| {
        let sequence = db
            .orchestration_max_sequence()
            .map_err(snapshot_error)?
            .max(0);
        if cursor > sequence
            || db
                .get_thread_shell_json(thread_id)
                .map_err(snapshot_error)?
                .is_none()
        {
            return Ok(None);
        }
        let gap: Vec<Value> = db
            .list_thread_orchestration_events_after(thread_id, cursor, 129)
            .map_err(snapshot_error)?
            .into_iter()
            .map(event_row_to_json)
            .collect();
        let bytes: usize = gap.iter().map(|event| event.to_string().len()).sum();
        Ok((gap.len() <= 128 && bytes <= 1_048_576).then_some((sequence, gap)))
    })
}

/// `orchestration.replayEvents`: every event past the cursor, like the TypeScript server.
/// The contract has no page size, and the web client treats an empty reply as proof that
/// it is in sync, so the reply is never truncated and a storage failure is an error, not
/// an empty array.
fn replay_events(
    state: &AppState,
    from_sequence_exclusive: i64,
    thread_id: Option<&str>,
) -> Result<Value, RpcError> {
    let from = from_sequence_exclusive.max(0);
    let rows = read_snapshot(state, |db| {
        match thread_id {
            Some(tid) => db.list_thread_orchestration_events_after(tid, from, i64::MAX),
            None => db.list_orchestration_events_after(from, i64::MAX),
        }
        .map_err(|err| {
            tracing::warn!(%err, "orchestration.replayEvents failed");
            RpcError::new("Failed to replay orchestration events")
        })
    })?;
    Ok(Value::Array(
        rows.into_iter().map(event_row_to_json).collect(),
    ))
}

/// Sequence of the thread's latest projected rollback/revert (0 when none). The web
/// client compares it across detail snapshots and replaces local history when it moves,
/// so messages removed by a rollback are not revived from its cache.
fn thread_history_revision_sequence(
    db: &saint_sqlite::SqliteStore,
    thread_id: &str,
    snapshot_seq: i64,
) -> Result<i64, RpcError> {
    db.connection()
        .query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events
             WHERE aggregate_kind = 'thread' AND stream_id = ?1
               AND event_type IN ('thread.reverted', 'thread.conversation-rolled-back')
               AND sequence <= ?2",
            (thread_id, snapshot_seq),
            |row| row.get::<_, i64>(0),
        )
        .map(|seq| seq.max(0))
        .map_err(snapshot_error)
}

/// The words of `input` in lowercase ASCII letters and digits. Accents are dropped, not the
/// letters under them: "Hub thử" is `hub`, `thu`.
pub(crate) fn ascii_words(input: &str) -> Vec<String> {
    use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};
    let plain: String = input
        .nfkd()
        .filter(|c| !is_combining_mark(*c))
        .map(|c| if matches!(c, 'đ' | 'Đ') { 'd' } else { c })
        .collect();
    plain
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// TypeScript `slugifyGroupTitle`.
fn slugify_group_title(title: &str) -> String {
    let mut slug = ascii_words(title).join("-");
    slug.truncate(72);
    match slug.trim_end_matches('-') {
        "" => "group".to_string(),
        slug => slug.to_string(),
    }
}

/// The first folder for a hub called `title` that no other hub has and that is not there yet:
/// titles may repeat, folders may not be shared (TypeScript `resolveGroupWorkspaceRoot`).
fn free_group_root(state: &AppState, title: &str) -> Result<PathBuf, RpcError> {
    let groups_root = &state.config.groups_workspace_root;
    let mut taken: HashSet<String> = std::fs::read_dir(groups_root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_lowercase())
        .collect();
    if let Some(db) = &state.db {
        let projects = db
            .lock()
            .unwrap()
            .list_projects()
            .map_err(|e| RpcError::new(e.to_string()))?;
        taken.extend(projects.iter().filter_map(|project| {
            let root = Path::new(&project.workspace_root);
            (project.kind == "group" && root.parent() == Some(groups_root))
                .then(|| root.file_name())
                .flatten()
                .map(|name| name.to_string_lossy().to_lowercase())
        }));
    }
    let base = slugify_group_title(title);
    let name = std::iter::once(base.clone())
        .chain((2..).map(|n| format!("{base}-{n}")))
        .find(|name| !taken.contains(name))
        .expect("numbers do not run out");
    Ok(groups_root.join(name))
}

pub(super) fn record_command_receipt(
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

pub(crate) async fn dispatch_command(
    state: Arc<AppState>,
    payload: Value,
) -> Result<Value, RpcError> {
    dispatch_command_scoped(state, payload, None).await
}

/// Dispatches a command for `scope`, the calling client on a client-scoped server (`None`
/// on an unscoped server and for the server's own reactors). A scoped client may only name
/// its own threads, projects and spaces, and projects and spaces it creates belong to it:
/// the server sets `ownerClientId`, never the command's sender.
pub(crate) async fn dispatch_command_scoped(
    state: Arc<AppState>,
    mut payload: Value,
    scope: Option<&str>,
) -> Result<Value, RpcError> {
    if let Some(scope) = scope {
        // The checks resolve symlinks on disk, so they run off the async runtime.
        let check_state = state.clone();
        let check_scope = scope.to_string();
        let command = payload.clone();
        tokio::task::spawn_blocking(move || {
            let model = crate::client_access::ClientReadModel::load(&check_state);
            if !crate::client_access::client_may_run_command(&check_scope, &command, &model) {
                return Err(crate::client_access::item_denied());
            }
            if !crate::client_access::client_may_record_command_paths(
                &check_state,
                &check_scope,
                &command,
                &model,
            ) {
                return Err(crate::client_access::folder_denied());
            }
            Ok(())
        })
        .await
        .map_err(|_| RpcError::new("Access check failed."))??;
    }
    let command_type = payload
        .get("type")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    if let Some(obj) = payload.as_object_mut() {
        match (scope, command_type.as_deref()) {
            (Some(scope), Some("project.create" | "space.create")) => {
                obj.insert(
                    "ownerClientId".to_string(),
                    Value::String(scope.to_string()),
                );
            }
            // Unscoped: a project keeps no owner, as before (a sent owner was never stored).
            (None, Some("project.create")) => {
                obj.remove("ownerClientId");
            }
            _ => {}
        }
    }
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
            let seq = emit_domain_event(
                &state,
                "space",
                space_id,
                "space.meta-updated",
                command_id,
                ev_payload,
            );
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
                db.lock().unwrap().soft_delete_space(space_id, &now).map_err(db_error)?;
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
                db.lock().unwrap().reorder_spaces(&ordered, &now).map_err(db_error)?;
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
                db.lock()
                    .unwrap()
                    .assign_projects_to_space(space_id, &project_ids, &now)
                    .map_err(db_error)?;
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
            let kind = payload
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("project");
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

            let folders = project_folders(kind, raw_root, payload.get("additionalFolders"))?;
            let workspace_root = if kind == "group" {
                let candidate = free_group_root(&state, title)?;
                std::fs::create_dir_all(&candidate).map_err(|e| {
                    RpcError::new(format!(
                        "Could not create the hub folder {}: {e}",
                        candidate.display()
                    ))
                })?;
                crate::project_agent::ensure_group_workspace_instructions(&candidate);
                normalize_display_path(&std::fs::canonicalize(&candidate).unwrap_or(candidate))
            } else {
                                let p = Path::new(raw_root);
                let root = project_folder::existing(raw_root, create_if_missing)?;

                let chats = &state.config.chat_workspace_root;
                if kind == "chat" && create_if_missing && p != chats && p.starts_with(chats) {
                    for folder in ["work", "outputs"] {
                        std::fs::create_dir_all(p.join(folder)).map_err(|error| {
                            RpcError::new(format!("Failed to create workspace directory: {error}"))
                        })?;
                    }
                }
                let studio = &state.config.studio_workspace_root;
                if kind == "studio" && create_if_missing && p.starts_with(studio) {
                    crate::studio_workspace::prepare(p).map_err(|error| {
                        RpcError::new(format!("Failed to create workspace directory: {error}"))
                    })?;
                }
                                root
            };


            let default_model_val = payload
                .get("defaultModelSelection")
                .cloned()
                .unwrap_or(Value::Null);
            let is_pinned = payload
                .get("isPinned")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let space_id = payload.get("spaceId").and_then(Value::as_str);
            let owner = payload.get("ownerClientId").and_then(Value::as_str);
            if let Some(db_mutex) = &state.db {
                let db = db_mutex.lock().unwrap();
                // One project per folder holds per client on a shared server: each client
                // sees only its own projects, so two clients may add the same folder.
                let existing = match owner {
                    Some(owner) => {
                        db.find_project_by_workspace_root_for_owner(&workspace_root, Some(owner))
                    }
                    None => db.find_project_by_workspace_root(&workspace_root),
                };
                if let Ok(Some(existing_id)) = existing {
                    if existing_id != project_id {
                        return Err(RpcError::with_code(
                            format!(
                                "Orchestration command invariant failed (project.create): Project '{existing_id}' already uses workspace root '{workspace_root}'."
                            ),
                            "ORCHESTRATION_COMMAND_REJECTED",
                        ));
                    }
                }
                let default_model_json =
                    (!default_model_val.is_null()).then(|| default_model_val.to_string());
                db.upsert_project_with_folders(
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
                    Some(&json!(folders).to_string()),
                )
                .map_err(|e| RpcError::new(e.to_string()))?;
                if owner.is_some() {
                    db.set_project_owner_client_id(&project_id, owner)
                        .map_err(|e| RpcError::new(e.to_string()))?;
                }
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
                    "additionalFolders": folders,
                    "ownerClientId": owner,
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
                        let create = payload["createWorkspaceRootIfMissing"] == true;
            let workspace_root = payload
                .get("workspaceRoot")
                .and_then(Value::as_str)
                .map(|root| project_folder::existing(root, create))
                .transpose()?;
            let workspace_root = workspace_root.as_deref();
            let mut moving = Vec::new();
            let kind = payload.get("kind").and_then(Value::as_str);
            let is_pinned = payload.get("isPinned").and_then(Value::as_bool);
            let scripts_json = payload.get("scripts").map(Value::to_string);
            let default_model_patch = payload
                .get("defaultModelSelection")
                .map(|v| (!v.is_null()).then(|| v.to_string()));
            let space_id_patch = payload.get("spaceId").map(|v| v.as_str());

            if let Some(db) = &state.db {
                let db = db.lock().unwrap();
                if workspace_root.is_some() || kind.is_some() {
                    if let Some(project) = db
                        .get_project_json(project_id)
                        .map_err(|e| RpcError::new(e.to_string()))?
                    {
                        project_folders(
                            kind.or_else(|| project["kind"].as_str())
                                .unwrap_or("project"),
                            workspace_root
                                .or_else(|| project["workspaceRoot"].as_str())
                                .unwrap_or(""),
                                                        project.get("additionalFolders"),
                        )?;
                        let old = project["workspaceRoot"].as_str().unwrap_or_default();
                        if let Some(root) = workspace_root.filter(|root| *root != old) {
                            let owner = project["ownerClientId"].as_str();
                            let user = db
                                .find_project_by_workspace_root_for_owner(root, owner)
                                .map_err(db_error)?;
                            if let Some(user) = user.filter(|user| user != project_id) {
                                return Err(RpcError::with_code(
                                    format!(
                                        "Orchestration command invariant failed (project.meta.update): Project '{user}' already uses workspace root '{root}'."
                                    ),
                                    "ORCHESTRATION_COMMAND_REJECTED",
                                ));
                            }
                            if project["kind"] == "project" {
                                let threads = db.list_threads_shell_json().map_err(db_error)?;
                                moving = project_folder::threads_that_move(
                                    &threads, project_id, old, root,
                                )?;
                            }
                        }
                    }
                }
                let saving = db.connection().unchecked_transaction().map_err(db_error)?;
                for (thread_id, folder) in &moving {
                    let folder = Some(Some(folder.as_str()));
                    db.update_thread_meta_patch(
                        thread_id, None, None, None, None, folder, None, None, None, None, None,
                        &now,
                    )
                    .map_err(db_error)?;
                }
                db.update_project_meta(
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
                saving.commit().map_err(db_error)?;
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
            if let Some(root) = workspace_root {
                ev_payload["workspaceRoot"] = json!(root);
            }
            let mut seq = emit_domain_event(
                &state,
                "project",
                project_id,
                "project.meta-updated",
                command_id,
                ev_payload,
            );
            emit_shell_project_upserted(&state, project_id, seq);
            for (thread_id, folder) in moving {
                seq = emit_domain_event(
                    &state,
                    "thread",
                    &thread_id,
                    "thread.meta-updated",
                    command_id,
                    json!({ "threadId": thread_id, "workingDirectory": folder, "updatedAt": now }),
                );
                emit_shell_thread_upserted(&state, &thread_id, seq);
            }
            record_command_receipt(&state, command_id, "project", project_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "project.delete" => {
            let project_id = payload
                .get("projectId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing projectId."))?;
            if let Some(db) = &state.db {
                db.lock().unwrap().soft_delete_project(project_id).map_err(db_error)?;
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
            apply_thread_create(&state, cmd_type, &payload, command_id, &now)
        }
        "thread.meta.update" => apply_thread_meta_update(&state, &payload, command_id, &now),
        "thread.activity.append" => {
            client_thread_commands::apply_thread_activity_append(&state, &payload, command_id)
        }
        "thread.claude-cache.respond" => {
            client_thread_commands::apply_claude_cache_respond(&state, &payload, command_id, &now)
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
                db.lock()
                    .unwrap()
                    .update_thread_runtime_mode(thread_id, runtime_mode, &now)
                    .map_err(db_error)?;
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
            let mut left_plan_mode = false;
            if let Some(db) = &state.db {
                let db = db.lock().unwrap();
                let previous = db.get_thread_shell_json(thread_id).ok().flatten();
                left_plan_mode = interaction_mode != "plan"
                    && previous.is_some_and(|thread| thread["interactionMode"] == "plan");
                db.update_thread_interaction_mode(thread_id, interaction_mode, &now)
                    .map_err(db_error)?;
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
            if left_plan_mode {
                goals::request(&state, thread_id, "interaction-mode-updated", None);
            }
            Ok(json!({ "sequence": seq }))
        }
        "thread.archive" | "thread.unarchive" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            thread_archive::handle(
                &state,
                cmd_type,
                thread_id,
                command_id,
                &now,
                cmd_type == "thread.archive",
            )
            .await
        }
        "thread.pin" | "thread.unpin" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let pinned = cmd_type == "thread.pin";
            if let Some(db) = &state.db {
                db.lock().unwrap().set_thread_pinned(thread_id, pinned).map_err(db_error)?;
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
            thread_archive::prepare_delete(&state, cmd_type, thread_id, command_id, &now)?;
            state.turn_runtime.clear_queued_turns(&state, thread_id).await;
            // The cleanup below stops the idle process.
            state.claude_processes.invalidate(thread_id);
            cancel_active_turn(&state, thread_id).await;
            if let Some(db) = &state.db {
                db.lock().unwrap().soft_delete_thread(thread_id).map_err(db_error)?;
            }
            remove_inline_visuals(&state, thread_id);
            goals::prune(&state, thread_id, "");
            state.computer.forget_thread(&state, thread_id);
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
            // TS `ThreadDeletionReactor`: terminals close, the worktree is reclaimed and a
            // manual delete is purged.
            crate::thread_lifecycle::after_thread_deleted(&state, thread_id, command_id);
            Ok(json!({ "sequence": seq }))
        }
        "thread.turn.interrupt" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            let turn_id = payload.get("turnId").and_then(Value::as_str);
            goals::pause(&state, thread_id);
            state.computer.stop(&state, thread_id);
            drop_waiting_messages(&state, thread_id).await;
            // The end of a subagent settles its thread; the turn around it goes on.
            let stopped = turn_tasks::stop_subagent(&state, thread_id).await;
            if !stopped && turn_tasks::runs_for_its_parent(&state, thread_id) {
                return Err(RpcError::new(
                    "This provider cannot stop one subagent. Stop the chat that started it to end both.",
                ));
            }
            let had_active = stopped || cancel_active_turn(&state, thread_id).await;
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
            // If a live turn task is active, let `run_live_provider_turn` settle once without wiping provider metadata.
            if !had_active {
                let (prov, inst, rmode) = existing_thread_session_meta(&state, thread_id);
                settle_thread_session(
                    &state,
                    thread_id,
                    "interrupted",
                    prov.as_deref(),
                    inst.as_deref(),
                    rmode.as_deref(),
                    None,
                );
            }
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.message.send-now" => {
            let field = |name: &str| {
                let value = payload.get(name).and_then(Value::as_str);
                value.ok_or_else(|| RpcError::new(format!("Missing {name}.")))
            };
            let (thread_id, message_id) = (field("threadId")?, field("messageId")?);
            if !state.turn_runtime.bring_forward(thread_id, message_id).await {
                let known = match state.db.as_ref().and_then(|db| db.lock().ok()) {
                    Some(db) => db.thread_message_json(thread_id, message_id).map_err(db_error)?,
                    None => None,
                };
                if known.is_none() {
                    return Err(RpcError::with_code(
                        format!("Orchestration command invariant failed ({cmd_type}): Message '{message_id}' does not exist in this chat."),
                        "ORCHESTRATION_COMMAND_REJECTED",
                    ));
                }
                // The agent read it, or its turn started, before the click arrived.
                let seq = match state.db.as_ref().and_then(|db| db.lock().ok()) {
                    Some(db) => db.orchestration_max_sequence().map_err(db_error)?.max(0),
                    None => 0,
                };
                record_command_receipt(&state, command_id, "thread", thread_id, seq);
                return Ok(json!({ "sequence": seq }));
            }
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.turn-interrupt-requested",
                command_id,
                json!({ "threadId": thread_id, "createdAt": now }),
            );
            // The turn that ends starts the message at the front of the queue.
            cancel_active_turn(&state, thread_id).await;
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.session.stop" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            goals::pause(&state, thread_id);
            state.computer.stop(&state, thread_id);
            drop_waiting_messages(&state, thread_id).await;
            cache_review::drop_held(&state, thread_id);
            // First, so the cancelled turn stops its Claude process instead of keeping it.
            forget_claude_session(&state, thread_id);
            let had_active = cancel_active_turn(&state, thread_id).await;
            // Still settle the cancelled turn if persistence fails, but don't issue
            // a successful receipt that would allow a restart with stale resume state.
            let cleared = state
                .db
                .as_ref()
                .map(|db| {
                    db.lock()
                        .map_err(|_| RpcError::new("Database lock poisoned"))?
                        .clear_provider_session_runtime(thread_id)
                        .map_err(|e| {
                            RpcError::new(format!("Failed to clear provider session: {e}"))
                        })
                })
                .transpose();
            let seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.session-stop-requested",
                command_id,
                json!({ "threadId": thread_id, "createdAt": now }),
            );
            if !had_active {
                let (prov, inst, rmode) = existing_thread_session_meta(&state, thread_id);
                settle_thread_session(
                    &state,
                    thread_id,
                    "stopped",
                    prov.as_deref(),
                    inst.as_deref(),
                    rmode.as_deref(),
                    None,
                );
            }
            cleared?;
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.approval.respond" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            sidechat::ensure_sidechat_executable(&state, cmd_type, thread_id)?;
            let request_id = payload
                .get("requestId")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| RpcError::new("Missing requestId."))?;
            let decision = payload
                .get("decision")
                .and_then(Value::as_str)
                .filter(|d| matches!(*d, "accept" | "acceptForSession" | "decline" | "cancel"))
                .ok_or_else(|| RpcError::new("Invalid approval decision."))?;
            let resolved = state
                .turn_runtime
                .resolve_pending_approval(&state, thread_id, request_id, decision, command_id)
                .await;
            if !resolved {
                let answered = state.db.as_ref().is_some_and(|db| {
                    let db = db.lock().unwrap();
                    db.interaction_is_settled(thread_id, "approval", request_id)
                        .unwrap_or(false)
                });
                // The app refreshes the chat when it reads "was already answered."
                // (`APPROVAL_ALREADY_ANSWERED_INVARIANT_MARKER` in packages/shared).
                return Err(if answered {
                    RpcError::with_code(
                        format!("Orchestration command invariant failed ({cmd_type}): Approval request '{request_id}' on thread '{thread_id}' was already answered."),
                        "ORCHESTRATION_COMMAND_REJECTED",
                    )
                } else {
                    RpcError::new("Request is no longer pending or could not be delivered.")
                });
            }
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
                    "resolved": resolved,
                    "createdAt": now,
                }),
            );
            emit_shell_thread_upserted(&state, thread_id, seq);
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.user-input.respond" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            sidechat::ensure_sidechat_executable(&state, cmd_type, thread_id)?;
            let request_id = payload
                .get("requestId")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| RpcError::new("Missing requestId."))?;
            let answers = payload
                .get("answers")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::new("Missing answers."))?;
            let mut wire = serde_json::Map::new();
            for (key, value) in answers {
                let values = match value {
                    Value::String(_) => json!([value]),
                    Value::Array(items) if items.iter().all(Value::is_string) => value.clone(),
                    _ => return Err(RpcError::new("Invalid user input answer.")),
                };
                wire.insert(key.clone(), json!({"answers":values}));
            }
            let resolved = state
                .turn_runtime
                .resolve_pending_user_input(
                    &state,
                    thread_id,
                    request_id,
                    Value::Object(wire),
                    command_id,
                )
                .await;
            if !resolved {
                return Err(RpcError::new(
                    "Request is no longer pending or could not be delivered.",
                ));
            }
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
                    "resolved": resolved,
                    "createdAt": now,
                }),
            );
            emit_shell_thread_upserted(&state, thread_id, seq);
            record_command_receipt(&state, command_id, "thread", thread_id, seq);
            Ok(json!({ "sequence": seq }))
        }
        "thread.pinned-message.add"
        | "thread.pinned-message.remove"
        | "thread.pinned-message.done.set"
        | "thread.pinned-message.label.set" => {
            handle_pinned_message_command(&state, cmd_type, &payload, command_id, &now)
        }
        "thread.turn.start" | "thread.turn.dispatch-queued" | "thread.message.edit-and-resend" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing threadId."))?;
            sidechat::ensure_sidechat_executable(&state, cmd_type, thread_id)?;
            // Only what already waited when the server started may wait behind a review.
            let behind_review = cache_review::is_open(&state, thread_id);
            if behind_review && payload["behindReview"] != true {
                return Err(RpcError::with_code(
                    format!("Orchestration command invariant failed ({cmd_type}): Answer the Claude cache review of the message that is waiting first."),
                    "ORCHESTRATION_COMMAND_REJECTED",
                ));
            }

            if super::project_import::is_import_pending(&state, thread_id)? {
                return Err(RpcError::with_code(
                    format!("Orchestration command invariant failed ({cmd_type}): This conversation is still being imported. Finish or retry its import before sending a message."),
                    "ORCHESTRATION_COMMAND_REJECTED",
                ));
            }
            // Without its folder the provider would start in the server's own.
            crate::managed_worktrees::restore_for_thread(&state, thread_id)
                .await
                .map_err(|err| {
                    RpcError::with_code(
                        format!("Orchestration command invariant failed ({cmd_type}): This chat's worktree was removed and could not be restored: {err}"),
                        "ORCHESTRATION_COMMAND_REJECTED",
                    )
                })?;
            let additional_directories = thread_folders(&state, thread_id)?;

            if let Some(ms) = payload.get("modelSelection") {
                validate_effort_value(ms, "Turn")?;
            }

            let answers_question = cmd_type == "thread.turn.start"
                && !payload["asyncUserInputResponse"].is_null();
            let mut payload = payload.clone();
            if answers_question {
                // An answer keeps the modes of its thread.
                if let Some(fields) = payload.as_object_mut() {
                    fields.remove("runtimeMode");
                    fields.remove("interactionMode");
                }
            }

            // Read persisted thread + project metadata so omitted modelSelection / cwd / modes resolve cleanly.
            let (
                effective_model_selection,
                effective_runtime_mode,
                effective_interaction_mode,
                effective_cwd,
            ) = resolve_thread_execution_context(&state, thread_id, &payload);

            let provider = effective_model_selection
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("claudeAgent")
                .to_string();
            if !additional_directories.is_empty()
                && !matches!(provider.as_str(), "codex" | "claudeAgent" | "antigravity")
            {
                return Err(RpcError::with_code(
                    "Provider does not support multi-folder projects.",
                    "ORCHESTRATION_COMMAND_REJECTED",
                ));
            }
            let source_proposed_plan = crate::proposed_plans::source_of(&state, thread_id, &payload)
                .map_err(|detail| {
                    RpcError::with_code(
                        format!("Orchestration command invariant failed ({cmd_type}): {detail}"),
                        "ORCHESTRATION_COMMAND_REJECTED",
                    )
                })?;
            let rejected = |detail: String| {
                RpcError::with_code(
                    format!("Orchestration command invariant failed ({cmd_type}): {detail}"),
                    "ORCHESTRATION_COMMAND_REJECTED",
                )
            };
            let answer = if answers_question {
                async_questions::Answer::of(&state, thread_id, &provider, &payload)
                    .map_err(rejected)?
            } else {
                None
            };
            let message_source = if answer.is_some() {
                "async-user-input"
            } else {
                "native"
            };
            // If editing and resending, validate the target message is the latest rollbackable user
            // message, roll back target + subsequent messages/turns, and reset the provider cursor.
            if cmd_type == "thread.message.edit-and-resend" {
                let target_msg_id = payload
                    .get("messageId")
                    .or_else(|| payload.pointer("/message/messageId"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        RpcError::with_code(
                            "Missing messageId for edit-and-resend.",
                            "ORCHESTRATION_COMMAND_REJECTED",
                        )
                    })?
                    .to_string();
                let target_msg_id = target_msg_id.as_str();
                if state.turn_runtime.has_active_turn(thread_id).await {
                    return Err(RpcError::with_code(
                        "Cannot edit and resend while a turn is running.",
                        "ORCHESTRATION_COMMAND_REJECTED",
                    ));
                }
                let (removed_msg_ids, removed_turn_ids) = if let Some(db_mutex) = &state.db {
                    let db = db_mutex.lock().unwrap();
                    let msgs = db.list_thread_messages_json(thread_id).map_err(db_error)?;
                    let target_idx = msgs
                        .iter()
                        .position(|m| m["id"].as_str() == Some(target_msg_id) && m["role"].as_str() == Some("user"))
                        .ok_or_else(|| {
                            RpcError::with_code(
                                format!("Only the latest rollbackable user message can be edited and resent (message '{target_msg_id}' not found)."),
                                "ORCHESTRATION_COMMAND_REJECTED",
                            )
                        })?;
                    let has_later_user = msgs[target_idx + 1..]
                        .iter()
                        .any(|m| m["role"].as_str() == Some("user"));
                    if has_later_user {
                        return Err(RpcError::with_code(
                            "Only the latest rollbackable user message can be edited and resent (newer user message exists).",
                            "ORCHESTRATION_COMMAND_REJECTED",
                        ));
                    }
                    keep_message_context(&mut payload, &msgs[target_idx], target_msg_id);
                    let message = &payload["message"];
                    // A file that is gone fails here, while the original message is still there.
                    let attachments = message["attachments"].as_array().map_or(&[][..], Vec::as_slice);
                    AttachmentInputs::read(&state.config.attachments_dir, attachments)?;
                    let list = |field: &str| {
                        let items = message[field].as_array().filter(|items| !items.is_empty());
                        items.map(|items| json!(items).to_string())
                    };
                    let (files, skills, mentions) = (list("attachments"), list("skills"), list("mentions"));
                    // The new message takes the place of the old one at once: its attachments stay
                    // in use throughout, and a crash before the turn starts loses nothing.
                    db.roll_back_messages(thread_id, &msgs[target_idx..], |db| {
                        db.upsert_thread_message_full(
                            thread_id,
                            target_msg_id,
                            None,
                            "user",
                            message["text"].as_str().unwrap_or_default(),
                            false,
                            files.as_deref(),
                            skills.as_deref(),
                            mentions.as_deref(),
                            "native",
                            Some("queue"),
                            Some("user"),
                            &now,
                            &now,
                        )
                    })
                    .map_err(db_error)?
                } else {
                    (Vec::new(), Vec::new())
                };
                forget_claude_session(&state, thread_id);
                let _ = emit_domain_event(
                    &state,
                    "thread",
                    thread_id,
                    "thread.message-edit-resend-requested",
                    command_id,
                    json!({
                        "threadId": thread_id,
                        "messageId": target_msg_id,
                        "rollbackTurnCount": removed_turn_ids.len(),
                        "removedTurnIds": removed_turn_ids,
                        "removedMessageIds": removed_msg_ids,
                        "createdAt": now,
                    }),
                );
                let _ = emit_domain_event(
                    &state,
                    "thread",
                    thread_id,
                    "thread.conversation-rolled-back",
                    command_id,
                    json!({
                        "threadId": thread_id,
                        "messageId": target_msg_id,
                        "removedMessageIds": removed_msg_ids,
                        "removedTurnIds": removed_turn_ids,
                        "createdAt": now,
                    }),
                );
            }

            // `thread.turn.dispatch-queued` can pop the next queued turn if no explicit message text was supplied.
            let popped_queued = if cmd_type == "thread.turn.dispatch-queued"
                && payload.pointer("/message/text").is_none()
                && payload.get("text").is_none()
            {
                state.turn_runtime.pop_next_queued_turn(thread_id).await
            } else {
                None
            };
            if let Some(queued) = popped_queued {
                let seq = start_queued_turn_execution(state.clone(), thread_id, queued);
                record_command_receipt(&state, command_id, "thread", thread_id, seq);
                return Ok(json!({ "sequence": seq }));
            }

            let message_text = payload
                .pointer("/message/text")
                .or_else(|| payload.get("text"))
                .or_else(|| payload.get("prompt"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let message_text = answer.as_ref().map_or(message_text, |answer| &answer.text);
            let message_id = payload
                .pointer("/message/messageId")
                .or_else(|| payload.get("messageId"))
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("msg-{}", Uuid::new_v4()));
            // A bare UUID, as TypeScript `TurnId.makeUnsafe(crypto.randomUUID())`.
            let turn_id = Uuid::new_v4().to_string();

            let mut attachments = payload["message"]["attachments"].clone();
            saint_sqlite::repo::with_selection_ids(&mut attachments, &message_id);
            let attachments = attachments.as_array().cloned().unwrap_or_default();
            let mut skills = payload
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
            let dispatch_mode = if answer.is_some() {
                "steer"
            } else {
                dispatch_mode
            };
            // TypeScript records an explicit "user" origin so a human resend overwrites the
            // origin of an automation-dispatched message instead of inheriting it.
            let dispatch_origin = Some(
                payload
                    .get("dispatchOrigin")
                    .and_then(Value::as_str)
                    .filter(|s| matches!(*s, "user" | "automation" | "agent"))
                    .unwrap_or("user"),
            );
            // The composer attaches the skill a person calls; agents and automations only write it.
            if skills.is_empty() && dispatch_origin != Some("user") {
                skills = crate::rpc::server_and_provider::called_skill(
                    &state,
                    &provider,
                    effective_cwd.as_deref(),
                    message_text,
                )
                .await;
            }
            let assistant_delivery_mode = payload
                .get("assistantDeliveryMode")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "streaming" | "buffered"))
                .unwrap_or("streaming");

            let provider_instance_id = effective_model_selection
                .get("instanceId")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| provider.clone());

            // Resolve and validate attachments BEFORE persisting state so missing attachments fail atomically.
            let mut base_prompt =
                crate::provider_runtime::enrich_prompt_with_skills_mentions_and_mode(
                    crate::computer::without_invocation(
                        goals::message_input(&message_id, message_text),
                        dispatch_origin,
                    ),
                    &skills,
                    &mentions,
                    &effective_interaction_mode,
                    effective_cwd.as_deref(),
                );
            let AttachmentInputs {
                images: image_attachments,
                paths: all_attachment_paths,
                managed_ids: managed_claim_ids,
                file_lines,
            } = AttachmentInputs::read(&state.config.attachments_dir, &attachments)?;
            append_attached_files(&mut base_prompt, &file_lines);

            let full_prompt = base_prompt;

            if let Some(answer) = &answer {
                answer
                    .save(&state, thread_id, &message_id, command_id)
                    .map_err(rejected)?;
            }

            // Claim managed attachment blobs atomically on turn submission.
            if !managed_claim_ids.is_empty() {
                if let Some(db) = &state.db {
                    let cid = command_id.unwrap_or(&turn_id);
                    // An unclaimed file is deleted later, under the message that shows it.
                    db.lock()
                        .unwrap()
                        .claim_managed_attachments(&managed_claim_ids, cid, &message_id)
                        .map_err(db_error)?;
                }
            }

            // A turn that is starting or saving its results counts too: a second one beside it
            // would settle or overwrite the first.
            let active_turn_running =
                behind_review || !state.turn_runtime.occupy(thread_id, &turn_id);
            // The app took the thread for idle and offered no choice, so the running turn gets
            // the message if it can take one.
            let seemed_idle = active_turn_running
                && !behind_review
                && startup_recovery::restore_live_turn(&state, thread_id).await;

            // Whoever sends these acts on the result of the turn, not on what follows it.
            let waits_for_tasks = payload["waitsForTasks"] == true
                || dispatch_origin.is_some_and(|origin| origin != "user");

            // The message waits in the chat and the running turn reads it at its next pause. One
            // that asks for something only the start of a turn can give waits for a turn of its own.
            let into_live_turn = payload["intoLiveTurn"] == true
                && dispatch_mode == "queue"
                && dispatch_origin == Some("user");
            let joins_live_turn = into_live_turn
                && source_proposed_plan.is_none()
                && !crate::harness_policy::is_native_slash_command(message_text);

            // Live steer fast path: Codex app-server (`turn/steer`) and Claude stream-json stdin
            // take the message without tearing down the active turn.
            let steer_attempt = if active_turn_running
                && (dispatch_mode == "steer" || (seemed_idle && !into_live_turn))
            {
                let message = crate::provider_runtime::LiveMessage {
                    waiting_id: None,
                    text: goals::with_goal(&state, thread_id, full_prompt.clone()),
                    images: image_attachments.clone(),
                };
                let runtime = &state.turn_runtime;
                Some(runtime.try_steer_active_turn(thread_id, message).await)
            } else {
                None
            };
            if steer_attempt == Some(crate::provider_runtime::SteerAttempt::Delivered) {
                if let Some(db_mutex) = &state.db {
                    let db = db_mutex.lock().unwrap();
                    let saved = db.upsert_thread_message_full(
                        thread_id,
                        &message_id,
                        None,
                        "user",
                        message_text,
                        false,
                        saved_list(&attachments).as_deref(),
                        saved_list(&skills).as_deref(),
                        saved_list(&mentions).as_deref(),
                        message_source,
                        Some("steer"),
                        dispatch_origin,
                        &now,
                        &now,
                    );
                    // The agent has it already, so an error would make the user send it twice.
                    warn_unsaved("steered message", saved);
                }
                let seq = emit_domain_event(
                    &state,
                    "thread",
                    thread_id,
                    "thread.message-sent",
                    command_id,
                    json!({
                        "threadId": thread_id,
                        "messageId": message_id,
                        "role": "user",
                        "text": message_text,
                        "turnId": Value::Null,
                        "streaming": false,
                        "source": message_source,
                        "attachments": attachments,
                        "dispatchMode": "steer",
                        "dispatchOrigin": dispatch_origin,
                        "startsNewTurn": false,
                        "createdAt": now,
                        "updatedAt": now,
                    }),
                );
                record_command_receipt(&state, command_id, "thread", thread_id, seq);
                return Ok(json!({ "sequence": seq }));
            }

            let computer = crate::computer::Intent::of(&payload, message_text, dispatch_origin);
            state.computer.remember(&turn_id, computer);

            // Queue path:
            // - `dispatchMode == "queue"`: enqueue behind the active turn without interrupting. With
            //   `intoLiveTurn` the active turn is offered the message as well and takes it out of
            //   the queue once the agent has read it.
            // - `dispatchMode == "steer"` when live native steer was not possible (e.g. Antigravity/ACP
            //   where `supportsNativeTurnSteering == false`): enqueue the steer turn AND request interrupt
            //   of the active turn so the queued steer immediately takes over as soon as it stops.
            if active_turn_running {
                if let Some(db_mutex) = &state.db {
                    let db = db_mutex.lock().unwrap();
                    let att_json = saved_list(&attachments);
                    let sk_json = saved_list(&skills);
                    let mn_json = saved_list(&mentions);
                    db.upsert_thread_message_full(
                        thread_id,
                        &message_id,
                        None,
                        "user",
                        message_text,
                        false,
                        att_json.as_deref(),
                        sk_json.as_deref(),
                        mn_json.as_deref(),
                        message_source,
                        Some(dispatch_mode),
                        dispatch_origin,
                        &now,
                        &now,
                    )
                    .map_err(db_error)?;
                }
                let msg_payload = json!({
                    "threadId": thread_id,
                    "messageId": message_id,
                    "role": "user",
                    "text": message_text,
                    "turnId": Value::Null,
                    "streaming": false,
                    "source": message_source,
                    "attachments": attachments,
                    "dispatchMode": dispatch_mode,
                    "dispatchOrigin": dispatch_origin,
                    "startsNewTurn": true,
                    "waiting": true,
                    "createdAt": now,
                    "updatedAt": now,
                });
                let seq = emit_domain_event(
                    &state,
                    "thread",
                    thread_id,
                    "thread.message-sent",
                    command_id,
                    msg_payload,
                );
                let delegated = crate::agent_gateway::claim_creator_context(
                    &state,
                    thread_id,
                    seq,
                    message_text,
                    &full_prompt,
                    dispatch_origin,
                    dispatch_mode,
                );
                let full_prompt = full_prompt + &delegated;
                // Saved before the running turn can take it from the queue, or its start would be
                // recorded first and the message would be sent again by the next server.
                let mut queued = json!({
                    "threadId": thread_id,
                    "messageId": message_id,
                    "turnId": turn_id,
                    "position": state.turn_runtime.queued_turn_count(thread_id).await + 1,
                    "intoLiveTurn": into_live_turn,
                    "modelSelection": effective_model_selection,
                    "runtimeMode": effective_runtime_mode,
                    "interactionMode": effective_interaction_mode,
                    "dispatchMode": dispatch_mode,
                    "dispatchOrigin": dispatch_origin,
                    "createdAt": now,
                });
                if let Some(plan) = &source_proposed_plan {
                    queued["sourceProposedPlan"] = plan.clone();
                }
                let queued_seq = emit_domain_event(
                    &state,
                    "thread",
                    thread_id,
                    "thread.turn-queued",
                    command_id,
                    queued,
                );
                if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
                    let saved =
                        db.save_waiting_message(queued_seq, thread_id, &message_id, dispatch_mode);
                    if let Err(error) = saved {
                        tracing::warn!(%error, thread_id, "Could not save a waiting message");
                    }
                }
                state
                    .turn_runtime
                    .enqueue_turn(
                        thread_id,
                        crate::provider_runtime::QueuedTurnItem {
                            command_id: command_id.map(ToString::to_string),
                            message_id: message_id.clone(),
                            turn_id: turn_id.clone(),
                            model_selection: effective_model_selection.clone(),
                            runtime_mode: effective_runtime_mode.clone(),
                            interaction_mode: effective_interaction_mode.clone(),
                            prompt: full_prompt,
                            image_attachments,
                            all_attachment_paths,
                            cwd: effective_cwd,
                            additional_directories,
                            dispatch_origin: dispatch_origin.map(ToString::to_string),
                            source_proposed_plan,
                            waits_for_tasks,
                            joins_live_turn,
                        },
                    )
                    .await;
                state.turn_runtime.offer_waiting(&state, thread_id).await;
                // A turn that is already closing finishes on its own; interrupting it would
                // discard a complete answer, so the steer simply runs next.
                let turn_closing =
                    steer_attempt == Some(crate::provider_runtime::SteerAttempt::TurnClosing);
                if dispatch_mode == "steer" && !turn_closing {
                    let _ = emit_domain_event(
                        &state,
                        "thread",
                        thread_id,
                        "thread.turn-interrupt-requested",
                        command_id,
                        json!({
                            "threadId": thread_id,
                            "createdAt": now,
                        }),
                    );
                    cancel_active_turn(&state, thread_id).await;
                }
                // The turn ahead may have ended before this one was in the queue.
                if !cache_review::is_open(&state, thread_id)
                    && state.turn_runtime.occupy(thread_id, &turn_id)
                {
                    let next = state.turn_runtime.next_turn(thread_id, &turn_id).await;
                    if let Some(next) = next {
                        start_queued_turn_execution(state.clone(), thread_id, next);
                    }
                }
                record_command_receipt(&state, command_id, "thread", thread_id, seq);
                return Ok(json!({ "sequence": seq }));
            }

            // A message the user has to review first is saved, but no turn starts.
            let review = cache_review::needed(
                &state,
                thread_id,
                &effective_model_selection,
                message_text,
                dispatch_origin,
            );

            // 1. Persist user message, running turn, and its session in SQLite.
            let (mut session_status, mut session_turn_id) =
                turn_start_session(None, thread_id, &provider, &provider_instance_id, &turn_id);
            if let Some(db_mutex) = &state.db {
                let db = db_mutex.lock().unwrap();
                let att_json = saved_list(&attachments);
                    let sk_json = saved_list(&skills);
                    let mn_json = saved_list(&mentions);
                if let Err(error) = db.upsert_thread_message_full(
                    thread_id,
                    &message_id,
                    None,
                    "user",
                    message_text,
                    false,
                    att_json.as_deref(),
                    sk_json.as_deref(),
                    mn_json.as_deref(),
                    message_source,
                    Some(dispatch_mode),
                    dispatch_origin,
                    &now,
                    &now,
                ) {
                    // No turn starts for a message that is not there after a restart.
                    state.turn_runtime.release(thread_id, &turn_id);
                    return Err(db_error(error));
                }
                warn_unsaved(
                    "queue state",
                    db.promote_waiting_message(thread_id, &message_id),
                );
                let by_user = dispatch_origin.is_none() || dispatch_origin == Some("user");
                warn_unsaved(
                    "last message time",
                    db.update_thread_last_message_at(thread_id, &now, by_user),
                );
                if review.is_none() {
                    let saved = db.upsert_projection_turn(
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
                    warn_unsaved("turn", saved);
                    save_source_plan(&db, thread_id, &turn_id, source_proposed_plan.as_ref());
                    warn_unsaved(
                        "latest turn",
                        db.update_thread_latest_turn(thread_id, Some(&turn_id), &now),
                    );
                    (session_status, session_turn_id) = turn_start_session(
                        Some(&db),
                        thread_id,
                        &provider,
                        &provider_instance_id,
                        &turn_id,
                    );
                } else {
                    (session_status, session_turn_id) = ("ready", None);
                }
                let saved = db.upsert_thread_session(
                    thread_id,
                    session_status,
                    Some(&provider),
                    Some(&provider_instance_id),
                    &effective_runtime_mode,
                    session_turn_id,
                    None,
                    &now,
                );
                warn_unsaved("session", saved);
            }

            // 2. Emit 100% schema-valid `thread.message-sent`, `thread.turn-start-requested`, and `thread.session-set`.
            let mut msg_payload = json!({
                "threadId": thread_id,
                "messageId": message_id,
                "role": "user",
                "text": message_text,
                "turnId": review.is_none().then_some(&turn_id),
                "streaming": false,
                "source": message_source,
                "attachments": attachments,
                "dispatchMode": dispatch_mode,
                "dispatchOrigin": dispatch_origin,
                "startsNewTurn": true,
                "createdAt": now,
                "updatedAt": now,
            });
            if !skills.is_empty() {
                msg_payload["skills"] = Value::Array(skills);
            }
            if !mentions.is_empty() {
                msg_payload["mentions"] = Value::Array(mentions);
            }
            let (seq, message_event_id) = emit_caused_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.message-sent",
                command_id,
                msg_payload,
                json!({}),
                None,
            );

            let mut requested = json!({
                "threadId": thread_id,
                "messageId": message_id,
                "modelSelection": effective_model_selection,
                "assistantDeliveryMode": assistant_delivery_mode,
                "dispatchMode": dispatch_mode,
                "dispatchOrigin": dispatch_origin,
                "runtimeMode": effective_runtime_mode,
                "interactionMode": effective_interaction_mode,
                "createdAt": now,
            });
            computer.describe(&mut requested);
            let held_plan = source_proposed_plan.clone();
            if let Some(source) = source_proposed_plan {
                requested["sourceProposedPlan"] = source;
            }
            let (requested_seq, _) = emit_caused_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.turn-start-requested",
                command_id,
                requested,
                json!({}),
                Some(&message_event_id),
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
                        "status": session_status,
                        "providerName": provider,
                        "providerInstanceId": provider_instance_id,
                        "runtimeMode": effective_runtime_mode,
                        "activeTurnId": session_turn_id,
                        "lastError": Value::Null,
                        "lastActivityAt": now,
                        "lastProgressAt": now,
                        "updatedAt": now,
                    }
                }),
            );
            emit_shell_thread_upserted(&state, thread_id, session_seq);
            record_command_receipt(&state, command_id, "thread", thread_id, seq);

            if cmd_type == "thread.message.edit-and-resend" {
                attachment_cleanup::release(&state, thread_id, attachment_cleanup::Release::Unused);
            }

            first_turn_names::spawn(
                &state,
                thread_id,
                first_turn_names::FirstMessage {
                    id: message_id.clone(),
                    text: message_text.to_string(),
                    attachments: attachments.clone(),
                    model_selection: effective_model_selection.clone(),
                },
            );

            let delegated = crate::agent_gateway::claim_creator_context(
                &state,
                thread_id,
                seq,
                message_text,
                &full_prompt,
                dispatch_origin,
                dispatch_mode,
            );
            let full_prompt = full_prompt + &delegated;
            if let Some(assessment) = review {
                state.turn_runtime.release(thread_id, &turn_id);
                let turn = crate::provider_runtime::QueuedTurnItem {
                    command_id: command_id.map(ToString::to_string),
                    message_id,
                    turn_id,
                    model_selection: effective_model_selection,
                    runtime_mode: effective_runtime_mode,
                    interaction_mode: effective_interaction_mode,
                    prompt: full_prompt,
                    image_attachments,
                    all_attachment_paths,
                    cwd: effective_cwd,
                    additional_directories,
                    dispatch_origin: dispatch_origin.map(ToString::to_string),
                    source_proposed_plan: held_plan,
                    waits_for_tasks,
                    joins_live_turn: false,
                };
                let held = cache_review::hold(&state, thread_id, turn, requested_seq, &assessment)?;
                emit_shell_thread_upserted(&state, thread_id, held);
            } else if !full_prompt.trim().is_empty() || !image_attachments.is_empty() {
                let req = LiveTurnRequest {
                    state: state.clone(),
                    thread_id: thread_id.to_string(),
                    turn_id: turn_id.clone(),
                    command_id: command_id.map(ToString::to_string),
                    model_selection: effective_model_selection,
                    runtime_mode: effective_runtime_mode,
                    interaction_mode: effective_interaction_mode,
                    prompt: full_prompt,
                    aside: None,
                    image_attachments,
                    all_attachment_paths,
                    cwd: effective_cwd,
                    additional_directories,
                    requested_at: now.to_string(),
                    waits_for_tasks,
                    woken: None,
                };
                tokio::spawn(async move {
                    run_live_provider_turn(req).await;
                });
            } else {
                state.turn_runtime.release(thread_id, &turn_id);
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
        "thread.task.stop" | "thread.task.background" => {
            turn_tasks::dispatch(&state, &payload, command_id, &now).await
        }
        "thread.checkpoint.revert" => {
            checkpoint_revert::dispatch(&state, &payload, command_id, &now).await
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
            let (removed_msg_ids, removed_turn_ids) = if let Some(db_mutex) = &state.db {
                let db = db_mutex.lock().unwrap();
                let msgs = db.list_thread_messages_json(thread_id).map_err(db_error)?;
                if let Some(target_idx) = msgs.iter().position(|m| {
                    m["id"].as_str() == Some(message_id) && m["role"].as_str() == Some("user")
                }) {
                    db.roll_back_messages(thread_id, &msgs[target_idx..], |_| Ok(()))
                        .map_err(db_error)?
                } else {
                    (Vec::new(), Vec::new())
                }
            } else {
                (Vec::new(), Vec::new())
            };
            forget_claude_session(&state, thread_id);
            attachment_cleanup::release(&state, thread_id, attachment_cleanup::Release::Unused);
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
            let done_seq = emit_domain_event(
                &state,
                "thread",
                thread_id,
                "thread.conversation-rolled-back",
                command_id,
                json!({
                    "threadId": thread_id,
                    "messageId": message_id,
                    "numTurns": num_turns,
                    "removedMessageIds": removed_msg_ids,
                    "removedTurnIds": removed_turn_ids,
                    "createdAt": now,
                }),
            );
            emit_shell_thread_upserted(&state, thread_id, done_seq);
            record_command_receipt(&state, command_id, "thread", thread_id, done_seq);
            Ok(json!({ "sequence": done_seq.max(seq) }))
        }
        other => Err(RpcError::with_code(
            format!("Unsupported orchestration command: {other}"),
            "ORCHESTRATION_COMMAND_REJECTED",
        )),
    }
}

/// Applies `thread.create` (and its fork/handoff variants): persists the thread and emits
/// `thread.created`. Shared by command dispatch and provider-native subagent materialization.
pub(super) fn apply_thread_create(
    state: &AppState,
    cmd_type: &str,
    payload: &Value,
    command_id: Option<&str>,
    now: &str,
) -> Result<Value, RpcError> {
    let now = now.to_string();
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
    // Group containers (Studio/group) strip worktree semantics; other projects derive the
    // associated worktree from the command (TS `resolveCreatedThreadWorkspaceMetadata`).
    let workspace = thread_metadata::resolve_created_thread_workspace(
        thread_metadata::project_kind(state, project_id).as_deref(),
        payload,
    );
    let branch = workspace.branch.as_deref();
    let worktree_path = workspace.worktree_path.as_deref();
    let env_mode = workspace.env_mode.as_str();
    let working_directory = workspace.working_directory.as_deref();
    // A standalone side chat (thread.create + sidechatContext) or a forked one
    // (thread.fork.create + sidechatSourceThreadId) starts its inactivity clock at creation.
    let sidechat_context = (cmd_type == "thread.create")
        .then(|| payload.get("sidechatContext").filter(|v| !v.is_null()))
        .flatten();
    if sidechat_context.is_some() {
        sidechat::validate_standalone_sidechat_create(cmd_type, payload)?;
    }
    let sidechat_source_thread_id = (cmd_type == "thread.fork.create")
        .then(|| {
            payload
                .get("sidechatSourceThreadId")
                .and_then(Value::as_str)
        })
        .flatten()
        .filter(|id| !id.is_empty());
    let sidechat_last_activity_at =
        (sidechat_context.is_some() || sidechat_source_thread_id.is_some()).then_some(now.as_str());
    let last_known_pr = if cmd_type == "thread.create" {
        payload.get("lastKnownPr").cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };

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
                    "importedAt": now,
                    "bootstrapStatus": "pending",
                })
            })
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let is_pinned = payload.get("isPinned").and_then(Value::as_bool);
    let parent_thread_id = payload.get("parentThreadId").and_then(Value::as_str);
    let fork_source_thread_id = if cmd_type == "thread.fork.create" {
        payload.get("sourceThreadId").and_then(Value::as_str)
    } else {
        payload.get("forkSourceThreadId").and_then(Value::as_str)
    };
    // The contract names the fork point `throughMessageId`; `forkSourceMessageId` is the
    // projected field (still accepted from Rust-side callers).
    let fork_source_message_id = payload
        .get("throughMessageId")
        .or_else(|| payload.get("forkSourceMessageId"))
        .and_then(Value::as_str);
    let creation_source = payload.get("creationSource").and_then(Value::as_str);
    let source_thread_id = payload.get("sourceThreadId").and_then(Value::as_str);
    let source_turn_id = payload.get("sourceTurnId").and_then(Value::as_str);
    let gateway_operation_id = payload.get("gatewayOperationId").and_then(Value::as_str);
    let gateway_operation_index = payload.get("gatewayOperationIndex").and_then(Value::as_i64);
    let subagent_agent_id = payload.get("subagentAgentId").and_then(Value::as_str);
    let subagent_nickname = payload.get("subagentNickname").and_then(Value::as_str);
    let subagent_role = payload.get("subagentRole").and_then(Value::as_str);
    let handoff_json_str = (!handoff_meta.is_null()).then(|| handoff_meta.to_string());
    let mut imported_events_payload: Vec<Value> = Vec::new();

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
        db.update_thread_lineage(
            &thread_id,
            is_pinned,
            parent_thread_id,
            fork_source_thread_id,
            fork_source_message_id,
            handoff_json_str.as_deref(),
            creation_source,
            source_thread_id,
            source_turn_id,
            &now,
        )
        .map_err(db_error)?;
        db.update_thread_subagent_fields(
            &thread_id,
            subagent_agent_id,
            subagent_nickname,
            subagent_role,
            gateway_operation_id,
            gateway_operation_index,
            &now,
        )
        .map_err(db_error)?;
        db.update_thread_meta_patch(
            &thread_id,
            None,
            None,
            None,
            None,
            Some(working_directory),
            None,
            None,
            None,
            None,
            None,
            &now,
        )
        .map_err(|e| RpcError::new(e.to_string()))?;
        use rusqlite::types::Value as Sql;
        let text = |v: Option<&str>| v.map_or(Sql::Null, |s| Sql::Text(s.to_string()));
        let json_col = |v: Option<&Value>| match v {
            Some(v) if !v.is_null() => Sql::Text(v.to_string()),
            _ => Sql::Null,
        };
        db.patch_thread_columns(
            &thread_id,
            &[
                (
                    "associated_worktree_path",
                    text(workspace.associated.path.as_deref()),
                ),
                (
                    "associated_worktree_branch",
                    text(workspace.associated.branch.as_deref()),
                ),
                (
                    "associated_worktree_ref",
                    text(workspace.associated.r#ref.as_deref()),
                ),
                (
                    "create_branch_flow_completed",
                    Sql::Integer(i64::from(workspace.create_branch_flow_completed)),
                ),
                ("last_known_pr_json", json_col(Some(&last_known_pr))),
                ("sidechat_source_thread_id", text(sidechat_source_thread_id)),
                ("sidechat_context_json", json_col(sidechat_context)),
                ("sidechat_last_activity_at", text(sidechat_last_activity_at)),
                ("sidechat_expired_at", Sql::Null),
            ],
            None,
        )
        .map_err(|e| RpcError::new(e.to_string()))?;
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
                    .or_else(|| m.get("id"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("msg-{}", Uuid::new_v4()));
                let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
                let text = m.get("text").and_then(Value::as_str).unwrap_or("");
                let created = m.get("createdAt").and_then(Value::as_str).unwrap_or(&now);
                let updated = m
                    .get("updatedAt")
                    .and_then(Value::as_str)
                    .unwrap_or(created);
                let att_json = m.get("attachments").map(Value::to_string);
                db.upsert_thread_message_full(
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
                )
                .map_err(db_error)?;
                imported_events_payload.push(json!({
                    "id": mid,
                    "role": role,
                    "text": text,
                    "source": source,
                    "createdAt": created,
                    "updatedAt": updated,
                }));
            }
        }
    }
    let mut created_payload = json!({
            "threadId": thread_id,
            "projectId": project_id,
            "title": title,
            "modelSelection": model_selection,
            "runtimeMode": runtime_mode,
            "interactionMode": interaction_mode,
            "envMode": env_mode,
            "branch": branch,
            "worktreePath": worktree_path,
            "workingDirectory": working_directory,
            "isPinned": is_pinned.unwrap_or(false),
            "parentThreadId": parent_thread_id,
            "forkSourceThreadId": fork_source_thread_id,
            "forkSourceMessageId": fork_source_message_id,
            "handoff": handoff_meta,
            "createdAt": now,
            "updatedAt": now,
    });
    // Same shape as the TypeScript decider: provenance only when a creation source is named,
    // subagent identity always (null when absent).
    if let Some(obj) = created_payload.as_object_mut() {
        if let Some(source) = creation_source {
            obj.insert("creationSource".into(), json!(source));
            obj.insert("sourceThreadId".into(), json!(source_thread_id));
            obj.insert("sourceTurnId".into(), json!(source_turn_id));
            obj.insert("gatewayOperationId".into(), json!(gateway_operation_id));
            obj.insert(
                "gatewayOperationIndex".into(),
                json!(gateway_operation_index),
            );
        }
        obj.insert("subagentAgentId".into(), json!(subagent_agent_id));
        obj.insert("subagentNickname".into(), json!(subagent_nickname));
        obj.insert("subagentRole".into(), json!(subagent_role));
        obj.insert(
            "associatedWorktreePath".into(),
            json!(workspace.associated.path),
        );
        obj.insert(
            "associatedWorktreeBranch".into(),
            json!(workspace.associated.branch),
        );
        obj.insert(
            "associatedWorktreeRef".into(),
            json!(workspace.associated.r#ref),
        );
        obj.insert(
            "createBranchFlowCompleted".into(),
            json!(workspace.create_branch_flow_completed),
        );
        match cmd_type {
            "thread.create" => {
                if let Some(context) = sidechat_context {
                    obj.insert("sidechatContext".into(), context.clone());
                    obj.insert("sidechatLastActivityAt".into(), json!(now));
                    obj.insert("sidechatExpiredAt".into(), Value::Null);
                }
                obj.insert("lastKnownPr".into(), last_known_pr.clone());
            }
            "thread.fork.create" => {
                obj.insert(
                    "sidechatSourceThreadId".into(),
                    json!(sidechat_source_thread_id),
                );
                obj.insert(
                    "sidechatLastActivityAt".into(),
                    json!(sidechat_last_activity_at),
                );
                obj.insert("sidechatExpiredAt".into(), Value::Null);
            }
            _ => {}
        }
        // The TypeScript event schema decodes absent sidechat fields to null and keeps an
        // absent fork message absent, so both servers publish the same payload.
        for key in [
            "sidechatSourceThreadId",
            "sidechatContext",
            "sidechatLastActivityAt",
            "sidechatExpiredAt",
        ] {
            obj.entry(key).or_insert(Value::Null);
        }
        if obj.get("forkSourceMessageId").is_some_and(Value::is_null) {
            obj.remove("forkSourceMessageId");
        }
        // TypeScript `ModelSelection` decoding fills `instanceId` from the provider.
        if let Some(selection) = obj.get_mut("modelSelection") {
            saint_sqlite::SqliteStore::normalize_model_selection(selection);
        }
    }
    let mut seq = emit_domain_event(
        state,
        "thread",
        &thread_id,
        "thread.created",
        command_id,
        created_payload,
    );
    if !imported_events_payload.is_empty() {
        seq = emit_domain_event(
            state,
            "thread",
            &thread_id,
            "thread.messages-imported",
            command_id,
            json!({
                "threadId": thread_id,
                "messages": imported_events_payload,
                "createdAt": now,
            }),
        );
    }
    emit_shell_thread_upserted(state, &thread_id, seq);
    record_command_receipt(state, command_id, "thread", &thread_id, seq);
    Ok(json!({ "sequence": seq }))
}

/// Applies `thread.meta.update`: patches the thread and emits `thread.meta-updated`.
pub(crate) fn apply_thread_meta_update(
    state: &AppState,
    payload: &Value,
    command_id: Option<&str>,
    now: &str,
) -> Result<Value, RpcError> {
    let now = now.to_string();
    let cmd_type = "thread.meta.update";
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new("Missing threadId."))?;
    let current_thread =
        thread_metadata::require_thread(state, cmd_type, thread_id, false)?.unwrap_or(Value::Null);
    // A snooze (or its due reminder) needs a live, unarchived thread.
    let expected_snoozed_until = payload.get("expectedSnoozedUntil");
    let snoozed_until = payload.get("snoozedUntil");
    if snoozed_until.is_some_and(|v| !v.is_null()) || expected_snoozed_until.is_some() {
        thread_metadata::require_thread(state, cmd_type, thread_id, true)?;
    }
    if let Some(expected) = expected_snoozed_until {
        let parse = |v: Option<&str>| {
            v.and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.timestamp_millis())
        };
        let current_ms = parse(current_thread["snoozedUntil"].as_str());
        if snoozed_until != Some(&Value::Null)
            || expected.is_null()
            || current_ms.is_none()
            || current_ms != parse(expected.as_str())
        {
            return Err(thread_metadata::invariant_error(
                cmd_type,
                format!("Thread '{thread_id}' snooze deadline changed before expiry."),
            ));
        }
        if current_ms.is_some_and(|ms| ms > Utc::now().timestamp_millis()) {
            return Err(thread_metadata::invariant_error(
                cmd_type,
                format!("Thread '{thread_id}' snooze reminder is not due."),
            ));
        }
    }
    let is_provider_handoff = payload
        .get("providerHandoff")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !is_provider_handoff
        && payload
            .get("providerHandoffStopsBackgroundTasks")
            .and_then(Value::as_bool)
            == Some(true)
    {
        return Err(thread_metadata::invariant_error(
            cmd_type,
            "Stopping background tasks is only allowed as part of a provider handoff.",
        ));
    }
    let handoff = is_provider_handoff
        .then(|| {
            provider_handoff::Handoff::check(state, payload, &current_thread, command_id)
        })
        .transpose()?;
    let effective = handoff.as_ref().map(|h| h.effective(payload, &now));
    let payload = effective.as_ref().unwrap_or(payload);
    let is_provider_handoff = handoff.as_ref().is_some_and(|h| !h.is_refused());
    let title = payload.get("title").and_then(Value::as_str);
    let is_pinned = payload.get("isPinned").and_then(Value::as_bool);
    let snoozed_patch = snoozed_until.map(|v| v.as_str());
    let notes_patch = payload.get("notes").map(|v| v.as_str());
    let model_json = payload.get("modelSelection").map(Value::to_string);
    if let Some(ms) = payload.get("modelSelection") {
        validate_effort_value(ms, "Thread")?;
    }
    // Desired states the server stamps (TS decider): `isSettled` -> `settledAt`, a due
    // snooze reminder -> `snoozeReminderAt` (and unsettles), goal timestamps.
    let workspace = thread_metadata::resolve_thread_workspace_patch(
        current_thread["projectId"]
            .as_str()
            .and_then(|pid| thread_metadata::project_kind(state, pid))
            .as_deref(),
        payload,
        &current_thread,
    );
    // After every refusal above, so a refused update leaves no goal file behind.
    let mut payload = std::borrow::Cow::Borrowed(payload);
    if let Some(goal) = payload["goal"].as_str() {
        if let Some(reference) = goals::store_large(state, thread_id, command_id, goal)? {
            payload.to_mut()["goal"] = json!(reference);
        }
    }
    let payload = payload.as_ref();
    let mut goal = thread_metadata::resolve_thread_goal_patch(payload, &current_thread, &now);
    let stored_goal = current_thread["goal"].as_str().unwrap_or_default();
    if let Some(last) = goal.goal_achievements.as_mut().and_then(Value::as_array_mut).and_then(|all| all.last_mut()) {
        if let Some(text) = goals::full_text(state, thread_id, stored_goal) {
            last["goal"] = json!(text);
        }
    }
    let goal_message = goals::starts_with_message(payload, &current_thread);
    let mut settled_patch: Option<Option<String>> = payload
        .get("isSettled")
        .and_then(Value::as_bool)
        .map(|settled| settled.then(|| now.clone()));
    let mut snooze_reminder_patch: Option<Option<String>> = snoozed_until.map(|_| None);
    if expected_snoozed_until.is_some() {
        snooze_reminder_patch = Some(Some(now.clone()));
        settled_patch = Some(None);
    }
    if let Some(db) = &state.db {
        let guard = db.lock().unwrap();
        guard
            .update_thread_meta_patch(
                thread_id,
                title,
                model_json.as_deref(),
                workspace.branch.as_ref().map(Option::as_deref),
                workspace.worktree_path.as_ref().map(Option::as_deref),
                workspace.working_directory.as_ref().map(Option::as_deref),
                is_pinned,
                snoozed_patch,
                settled_patch.as_ref().map(Option::as_deref),
                notes_patch,
                goal.goal.as_deref().map(Some),
                &now,
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        use rusqlite::types::Value as Sql;
        let text = |v: &Option<String>| v.clone().map_or(Sql::Null, Sql::Text);
        let json_col = |v: &Value| {
            if v.is_null() {
                Sql::Null
            } else {
                Sql::Text(v.to_string())
            }
        };
        let mut columns: Vec<(&str, Sql)> = Vec::new();
        if let Some(env) = &workspace.env_mode {
            columns.push(("env_mode", Sql::Text(env.clone())));
        }
        for (column, value) in [
            ("associated_worktree_path", &workspace.associated.path),
            ("associated_worktree_branch", &workspace.associated.branch),
            ("associated_worktree_ref", &workspace.associated.r#ref),
            ("snooze_reminder_at", &snooze_reminder_patch),
            ("goal_started_at", &goal.goal_started_at),
            ("goal_paused_at", &goal.goal_paused_at),
        ] {
            if let Some(v) = value {
                columns.push((column, text(v)));
            }
        }
        if let Some(done) = workspace.projected_create_branch_flow_completed(&current_thread) {
            columns.push((
                "create_branch_flow_completed",
                Sql::Integer(i64::from(done)),
            ));
        }
        if let Some(achievements) = &goal.goal_achievements {
            columns.push(("goal_achievements_json", json_col(achievements)));
        }
        for (column, key) in [
            ("last_known_pr_json", "lastKnownPr"),
            ("handoff_json", "handoff"),
            ("pinned_messages_json", "pinnedMessages"),
        ] {
            if let Some(v) = payload.get(key) {
                columns.push((column, json_col(v)));
            }
        }
        if !columns.is_empty() {
            guard
                .patch_thread_columns(thread_id, &columns, None)
                .map_err(|e| RpcError::new(e.to_string()))?;
        }
        if is_provider_handoff {
            let _ = guard.clear_provider_session_runtime(thread_id);
        }
        let parent_thread_id = payload.get("parentThreadId").and_then(Value::as_str);
        if parent_thread_id.is_some() {
            guard
                .update_thread_lineage(
                    thread_id,
                    None,
                    parent_thread_id,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    &now,
                )
                .map_err(|e| RpcError::new(e.to_string()))?;
        }
        let subagent_agent_id = payload.get("subagentAgentId").and_then(Value::as_str);
        let subagent_nickname = payload.get("subagentNickname").and_then(Value::as_str);
        let subagent_role = payload.get("subagentRole").and_then(Value::as_str);
        if subagent_agent_id.is_some() || subagent_nickname.is_some() || subagent_role.is_some() {
            guard
                .update_thread_subagent_fields(
                    thread_id,
                    subagent_agent_id,
                    subagent_nickname,
                    subagent_role,
                    None,
                    None,
                    &now,
                )
                .map_err(|e| RpcError::new(e.to_string()))?;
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
            "isPinned",
            "parentThreadId",
            "subagentAgentId",
            "subagentNickname",
            "subagentRole",
            "handoff",
            "lastKnownPr",
            "pinnedMessages",
            "notes",
            "goalStartBehavior",
        ] {
            if let Some(v) = payload.get(key) {
                obj.insert(key.into(), v.clone());
            }
        }
        workspace.write_event_fields(obj);
        if let Some(v) = &settled_patch {
            obj.insert("settledAt".into(), thread_metadata::opt_string(v));
        }
        if let Some(v) = snoozed_until {
            obj.insert("snoozedUntil".into(), v.clone());
        }
        if let Some(v) = &snooze_reminder_patch {
            obj.insert("snoozeReminderAt".into(), thread_metadata::opt_string(v));
        }
        goal.write_event_fields(obj);
        if goal_message {
            obj.insert("goalStartBehavior".into(), json!("defer"));
        }
        if is_provider_handoff {
            let mut handoff = json!({
                "sourceModelSelection": current_thread["modelSelection"],
            });
            if payload
                .get("providerHandoffStopsBackgroundTasks")
                .and_then(Value::as_bool)
                == Some(true)
            {
                handoff["stopBackgroundTasks"] = Value::Bool(true);
            }
            obj.insert("providerHandoff".into(), handoff);
        }
    }
    let mut seq = emit_domain_event(
        state,
        "thread",
        thread_id,
        "thread.meta-updated",
        command_id,
        meta_payload,
    );
    if let Some(handoff) = &handoff {
        seq = handoff.finish(state, command_id, &now);
    }
    emit_shell_thread_upserted(state, thread_id, seq);
    record_command_receipt(state, command_id, "thread", thread_id, seq);
    if let Some(text) = &goal.goal {
        goals::prune(state, thread_id, text);
        if goal_message {
            goals::send_first_message(state, thread_id, text, command_id);
        }
    }
    let running = |patch: &thread_metadata::FieldPatch| matches!(patch, Some(Some(_)));
    let begins = running(&goal.goal_started_at) && !running(&goal.goal_paused_at);
    if begins && !goal_message && payload["goalStartBehavior"] != "defer" {
        goals::request(state, thread_id, "goal-updated", None);
    }
    Ok(json!({ "sequence": seq }))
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
            let done = payload
                .get("done")
                .and_then(Value::as_bool)
                .unwrap_or(false);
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
        db.lock()
            .unwrap()
            .update_thread_pinned_messages(thread_id, &Value::Array(pins).to_string(), now)
            .map_err(db_error)?;
    }
    let seq = emit_domain_event(
        state, "thread", thread_id, event_type, command_id, ev_payload,
    );
    record_command_receipt(state, command_id, "thread", thread_id, seq);
    Ok(json!({ "sequence": seq }))
}

pub(crate) fn find_attachment_path(attachments_dir: &Path, id: &str) -> Option<PathBuf> {
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        return None;
    }
    let prefix = format!("{id}.");
    // Support TS v2 sharded content store (`attachments/objects/<2 hex>/<id><ext>`).
    if let Some(hex_part) = id.strip_prefix("att_v2_") {
        if hex_part.len() >= 2 {
            let shard_dir = attachments_dir.join("objects").join(&hex_part[..2]);
            if let Ok(rd) = std::fs::read_dir(&shard_dir) {
                for entry in rd.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if (name == id || name.starts_with(&prefix)) && entry.path().is_file() {
                        return Some(entry.path());
                    }
                }
            }
        }
    }
    let rd = std::fs::read_dir(attachments_dir).ok()?;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if (name == id || name.starts_with(&prefix)) && entry.path().is_file() {
            return Some(entry.path());
        }
    }
    None
}

fn resolve_thread_execution_context(
    state: &AppState,
    thread_id: &str,
    payload: &Value,
) -> (Value, String, String, Option<String>) {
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

    if let Some(db_mutex) = &state.db {
        if let Ok(db) = db_mutex.lock() {
            if let Ok(Some(thread)) = db.get_thread_json(thread_id) {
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
                                cwd = crate::agent_gateway::thread_write_tools::thread_worktree_cwd(&thread)
                    .or_else(|| {
                        thread["workingDirectory"]
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                            .map(ToString::to_string)
                    });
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
    )
}

/// A command whose change was not saved fails; reporting it as done would lose it on restart.
fn db_error(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(format!("Saint could not save the change: {error}"))
}

/// For state beside a turn that goes on anyway.
fn warn_unsaved<T>(what: &str, saved: Result<T, saint_sqlite::SqliteStoreError>) {
    if let Err(error) = saved {
        tracing::warn!(%error, what, "Could not save the state of a turn");
    }
}

/// Remembers on the turn's row which proposed plan it implements.
fn save_source_plan(
    db: &saint_sqlite::SqliteStore,
    thread_id: &str,
    turn_id: &str,
    source: Option<&Value>,
) {
    let Some(source) = source else { return };
    if let (Some(thread), Some(plan)) = (source["threadId"].as_str(), source["planId"].as_str()) {
        warn_unsaved(
            "source plan",
            db.set_turn_source_plan(thread_id, turn_id, thread, plan),
        );
    }
}

pub(crate) async fn cancel_active_turn(state: &AppState, thread_id: &str) -> bool {
    let runtime_canceled = state
        .turn_runtime
        .cancel_matching_turn(state, thread_id, None)
        .await;
    let legacy_tx = state.active_turn_cancels.lock().await.remove(thread_id);
    if let Some(tx) = legacy_tx {
        let _ = tx.send(());
        true
    } else {
        runtime_canceled
    }
}

fn start_queued_turn_execution(
    state: Arc<AppState>,
    thread_id: &str,
    queued: crate::provider_runtime::QueuedTurnItem,
) -> i64 {
    start_turn_execution(state, thread_id, queued, None)
}

/// Starts the turn `turn_id` for a Claude process that went on by itself between two turns.
fn start_woken_turn(turn_id: String, process: claude_live::ClaudeProcess) {
    let Some(background) = &process.background else {
        return;
    };
    let last = &background.turn;
    let (state, thread_id) = (last.state.clone(), last.thread_id.clone());
    let turn = crate::provider_runtime::QueuedTurnItem {
        command_id: None,
        message_id: String::new(),
        turn_id,
        model_selection: last.model_selection.clone(),
        runtime_mode: last.runtime_mode.clone(),
        interaction_mode: last.interaction_mode.clone(),
        prompt: String::new(),
        image_attachments: Vec::new(),
        all_attachment_paths: Vec::new(),
        cwd: last.cwd.clone(),
        additional_directories: last.additional_directories.clone(),
        dispatch_origin: None,
        source_proposed_plan: None,
        waits_for_tasks: false,
        joins_live_turn: false,
    };
    start_turn_execution(state, &thread_id, turn, Some(Box::new(process)));
}

/// Tells the clients which turn a waiting message started, so its answer shows under it.
fn announce_message_turn(
    state: &AppState,
    thread_id: &str,
    queued: &crate::provider_runtime::QueuedTurnItem,
) {
    let started = json!({ "turnId": queued.turn_id, "startsNewTurn": true });
    announce_message(state, thread_id, queued, started);
}

/// Sends the stored message of a queued turn again, with `changes`.
fn announce_message(
    state: &AppState,
    thread_id: &str,
    queued: &crate::provider_runtime::QueuedTurnItem,
    changes: Value,
) {
    let message = state.db.as_ref().and_then(|db| {
        let db = db.lock().ok()?;
        db.thread_message_json(thread_id, &queued.message_id).ok()?
    });
    let Some(mut message) = message else { return };
    let Some(fields) = message.as_object_mut() else {
        return;
    };
    fields.remove("id");
    fields.insert("threadId".into(), json!(thread_id));
    fields.insert("messageId".into(), json!(queued.message_id));
    fields.extend(changes.as_object().cloned().unwrap_or_default());
    emit_domain_event(
        state,
        "thread",
        thread_id,
        "thread.message-sent",
        queued.command_id.as_deref(),
        message,
    );
}

/// The agent read a waiting message in the middle of its turn: the message leaves the queue and
/// the chat shows it where it was read.
pub(crate) async fn waiting_message_read(state: &AppState, thread_id: &str, message_id: &str) {
    let Some(queued) = state.turn_runtime.take_waiting(thread_id, message_id).await else {
        return;
    };
    if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
        warn_unsaved("queue state", db.waiting_message_read(thread_id, message_id));
    }
    announce_message(state, thread_id, &queued, json!({ "startsNewTurn": false }));
}

/// Empties the queue because the user stops the thread. The messages stay in the chat, and the
/// next turn hands them over.
async fn drop_waiting_messages(state: &AppState, thread_id: &str) {
    for queued in state.turn_runtime.clear_queued_turns(state, thread_id).await {
        announce_message(state, thread_id, &queued, json!({}));
    }
}

fn start_turn_execution(
    state: Arc<AppState>,
    thread_id: &str,
    queued: crate::provider_runtime::QueuedTurnItem,
    woken: Option<Box<claude_live::ClaudeProcess>>,
) -> i64 {
    let now = now_iso();
    state.turn_runtime.hand_over(thread_id, &queued.turn_id);
    let provider = queued
        .model_selection
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("claudeAgent")
        .to_string();
    let provider_instance_id = queued
        .model_selection
        .get("instanceId")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| provider.clone());

    let (mut session_status, mut session_turn_id) = turn_start_session(
        None,
        thread_id,
        &provider,
        &provider_instance_id,
        &queued.turn_id,
    );
    if let Some(db_mutex) = &state.db {
        if let Ok(db) = db_mutex.lock() {
            let saved = db.upsert_projection_turn(
                thread_id,
                &queued.turn_id,
                Some(queued.message_id.as_str()).filter(|id| !id.is_empty()),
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
            warn_unsaved("turn", saved);
            let source = queued.source_proposed_plan.as_ref();
            save_source_plan(&db, thread_id, &queued.turn_id, source);
            warn_unsaved(
                "queue state",
                db.promote_waiting_message(thread_id, &queued.message_id),
            );
            warn_unsaved(
                "latest turn",
                db.update_thread_latest_turn(thread_id, Some(&queued.turn_id), &now),
            );
            (session_status, session_turn_id) = turn_start_session(
                Some(&db),
                thread_id,
                &provider,
                &provider_instance_id,
                &queued.turn_id,
            );
            let saved = db.upsert_thread_session(
                thread_id,
                session_status,
                Some(&provider),
                Some(&provider_instance_id),
                &queued.runtime_mode,
                session_turn_id,
                None,
                &now,
            );
            warn_unsaved("session", saved);
        }
    }

    announce_message_turn(&state, thread_id, &queued);

    let mut requested = json!({
        "threadId": thread_id,
        "messageId": queued.message_id,
        "modelSelection": queued.model_selection,
        "dispatchMode": "queue",
        "dispatchOrigin": queued.dispatch_origin.as_deref().unwrap_or("user"),
        "runtimeMode": queued.runtime_mode,
        "interactionMode": queued.interaction_mode,
        "createdAt": now,
    });
    if let Some(computer) = state.computer.intent(&queued.turn_id) {
        computer.describe(&mut requested);
    }
    if let Some(source) = queued.source_proposed_plan {
        requested["sourceProposedPlan"] = source;
    }
    // A compaction the user chose in a cache review and a goal turn start without a message.
    let no_message = queued.message_id.is_empty();
    let compaction = no_message && queued.prompt == "/compact";
    if !no_message {
        let _ = emit_domain_event(
            &state,
            "thread",
            thread_id,
            "thread.turn-start-requested",
            queued.command_id.as_deref(),
            requested,
        );
    }
    let session_seq = emit_domain_event(
        &state,
        "thread",
        thread_id,
        "thread.session-set",
        queued.command_id.as_deref(),
        json!({
            "threadId": thread_id,
            "session": {
                "threadId": thread_id,
                "status": session_status,
                "providerName": provider,
                "providerInstanceId": provider_instance_id,
                "runtimeMode": queued.runtime_mode,
                "activeTurnId": session_turn_id,
                "lastError": Value::Null,
                "lastActivityAt": now,
                "lastProgressAt": now,
                "updatedAt": now,
            }
        }),
    );
    emit_shell_thread_upserted(&state, thread_id, session_seq);

    let req = LiveTurnRequest {
        state,
        thread_id: thread_id.to_string(),
        turn_id: queued.turn_id,
        command_id: queued.command_id,
        model_selection: queued.model_selection,
        runtime_mode: queued.runtime_mode,
        interaction_mode: queued.interaction_mode,
        prompt: queued.prompt,
        aside: None,
        image_attachments: queued.image_attachments,
        all_attachment_paths: queued.all_attachment_paths,
        cwd: queued.cwd,
        additional_directories: queued.additional_directories,
        requested_at: now.to_string(),
        waits_for_tasks: queued.waits_for_tasks,
        woken,
    };
    tokio::spawn(async move {
        let (state, thread, turn) = (req.state.clone(), req.thread_id.clone(), req.turn_id.clone());
        run_live_provider_turn(req).await;
        if compaction {
            cache_review::after_compaction(&state, &thread, &turn);
        }
    });
    session_seq
}

fn existing_thread_session_meta(
    state: &AppState,
    thread_id: &str,
) -> (Option<String>, Option<String>, Option<String>) {
    let Some(db_mutex) = &state.db else {
        return (None, None, None);
    };
    let Ok(db) = db_mutex.lock() else {
        return (None, None, None);
    };
    let Ok(Some(thread)) = db.get_thread_json(thread_id) else {
        return (None, None, None);
    };
    let prov = thread
        .pointer("/session/providerName")
        .or_else(|| thread.pointer("/modelSelection/provider"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let inst = thread
        .pointer("/session/providerInstanceId")
        .or_else(|| thread.pointer("/modelSelection/instanceId"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| prov.clone());
    let rmode = thread
        .pointer("/session/runtimeMode")
        .or_else(|| thread.get("runtimeMode"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    (prov, inst, rmode)
}

/// The session a turn starts from (TypeScript `deriveTurnStartSession`): a Claude session that
/// is ready for the same provider goes straight to `running`, any other is `starting`, and the
/// turn becomes active once Claude has it. Other providers run one process per turn, so their
/// turn is active at once.
fn turn_start_session<'a>(
    db: Option<&saint_sqlite::SqliteStore>,
    thread_id: &str,
    provider: &str,
    instance_id: &str,
    turn_id: &'a str,
) -> (&'static str, Option<&'a str>) {
    if provider != "claudeAgent" {
        return ("running", Some(turn_id));
    }
    let session = db
        .and_then(|db| db.get_thread_shell_json(thread_id).ok().flatten())
        .map(|thread| thread["session"].clone())
        .unwrap_or_default();
    let warm = session["status"] == "ready"
        && session["providerName"] == provider
        && session["providerInstanceId"]
            .as_str()
            .map_or(true, |bound| bound == instance_id);
    (if warm { "running" } else { "starting" }, None)
}

/// How the process that runs a Claude turn came to be.
#[derive(Clone, Copy, PartialEq)]
enum ClaudeStart {
    New,
    Live { model_changed: bool },
}

/// Publishes what TypeScript projects between a Claude turn's request and its first output:
/// `session.started`, `session.configured` and `session.state.changed` of a new process (or
/// `session.configured` after a model switch), then `turn.started`.
fn announce_claude_turn(
    req: &LiveTurnRequest,
    instance_id: &str,
    model: Option<&str>,
    auto_compact_window: Option<u64>,
    start: ClaudeStart,
) {
    let provider = "claudeAgent";
    let session_set = |status: &str, turn_id: Option<&str>, at: &str| {
        emit_domain_event(
            &req.state,
            "thread",
            &req.thread_id,
            "thread.session-set",
            None,
            json!({
                "threadId": req.thread_id,
                "session": {
                    "threadId": req.thread_id,
                    "status": status,
                    "providerName": provider,
                    "providerInstanceId": instance_id,
                    "runtimeMode": req.runtime_mode,
                    "activeTurnId": turn_id,
                    "lastError": Value::Null,
                    "lastActivityAt": at,
                    "lastProgressAt": at,
                    "updatedAt": at,
                }
            }),
        )
    };
    // The turn row already exists here, and clients settle a running turn on a `ready` session
    // unless that session predates it. The stored session stays `starting` for the same reason.
    let before_turn = chrono::DateTime::parse_from_rfc3339(&req.requested_at)
        .map(|at| at.with_timezone(&Utc) - chrono::Duration::milliseconds(1))
        .unwrap_or_else(|_| Utc::now())
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    if start == ClaudeStart::New {
        session_set("ready", None, &before_turn);
    }
    if let Some(db) = req.state.db.as_ref().and_then(|db| db.lock().ok()) {
        let config = json!({ "model": model, "autoCompactWindow": auto_compact_window });
        match start {
            ClaudeStart::New => {
                crate::runtime_journal::record_session_ready(&db, &req.thread_id, &now_iso(), config)
            }
            ClaudeStart::Live { model_changed: true } => {
                crate::runtime_journal::record_configured(&db, &req.thread_id, &now_iso(), config)
            }
            ClaudeStart::Live { model_changed: false } => {}
        }
    }
    if start != (ClaudeStart::Live { model_changed: false }) {
        emit_activity_record(
            &req.state,
            &req.thread_id,
            None,
            &Uuid::new_v4().to_string(),
            &now_iso(),
            "info",
            "context-window.configured",
            "Context window configured",
            auto_compact_window.map_or_else(
                || json!({ "cleared": true }),
                |tokens| json!({ "maxTokens": tokens }),
            ),
        );
    }
    if start == ClaudeStart::New {
        session_set("ready", None, &before_turn);
    }

    let now = now_iso();
    if let Some(db) = &req.state.db {
        if let Ok(db) = db.lock() {
            let saved = db.upsert_thread_session(
                &req.thread_id,
                "running",
                Some(provider),
                Some(instance_id),
                &req.runtime_mode,
                Some(&req.turn_id),
                None,
                &now,
            );
            warn_unsaved("session", saved);
        }
    }
    let seq = session_set("running", Some(&req.turn_id), &now);
    emit_shell_thread_upserted(&req.state, &req.thread_id, seq);
    emit_turn_started_activity(&req.state, &req.thread_id, &req.turn_id, provider, model);
}

/// Publishes Claude's fast-mode state when it differs from the last one (TypeScript
/// `claudeFastModeSignature` and `buildFastModeStatePayload`).
fn fast_mode_change(known: &mut Option<Value>, line: &Value) -> Option<Value> {
    let state = line["fast_mode_state"]
        .as_str()
        .filter(|state| matches!(*state, "on" | "off" | "cooldown"))?;
    let mut payload = json!({ "state": state });
    if let Some(reason) = line["fast_mode_disabled_reason"].as_str().filter(|r| !r.is_empty()) {
        payload["disabledReason"] = json!(reason);
    }
    if known.as_ref() == Some(&payload) {
        return None;
    }
    *known = Some(payload.clone());
    Some(payload)
}

fn emit_fast_mode_state(state: &AppState, thread_id: &str, turn_id: &str, payload: Value) {
    emit_activity(
        state,
        thread_id,
        turn_id,
        "info",
        "fast-mode.state",
        "Fast mode state reported",
        payload,
    );
}

/// Drops a thread's Claude conversation: the cached session id and the live process holding it.
pub(crate) fn forget_claude_session(state: &AppState, thread_id: &str) {
    if let Ok(mut sessions) = state.claude_sessions.lock() {
        sessions.remove(thread_id);
    }
    state.claude_processes.retire(thread_id);
    state.turn_runtime.revoke_session_grant(thread_id);
}

/// The task list Claude keeps and what is known about its prompt cache, both saved with the
/// conversation they belong to.
fn load_claude_state(
    state: &AppState,
    thread_id: &str,
) -> (crate::task_lists::ClaudeTasks, Option<Value>) {
    let binding = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok())
        .and_then(|db| db.get_provider_session_binding(thread_id).ok().flatten())
        .filter(|(provider, _)| provider == "claudeAgent");
    let Some((_, cursor)) = binding else {
        return Default::default();
    };
    let mut tasks = crate::task_lists::ClaudeTasks::restore(&cursor["trackedTasks"]);
    tasks.forget_finished();
    (tasks, crate::claude_cache::restore(&cursor))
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
            let saved = db.upsert_thread_session(
                thread_id,
                status,
                provider_name,
                provider_instance_id,
                rt,
                None,
                last_error,
                &now,
            );
            warn_unsaved("session", saved);
            if let Ok(Some(latest)) = db.get_latest_turn_json(thread_id) {
                if latest["state"].as_str() == Some("running") {
                    if let Some(tid) = latest["turnId"].as_str() {
                        let turn_state = match status {
                            "error" => "error",
                            "interrupted" | "stopped" => "interrupted",
                            _ => "completed",
                        };
                        let saved = db.upsert_projection_turn(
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
                        warn_unsaved("turn", saved);
                    }
                }
            }
        }
    }
    super::features::settle_automation_turns(state, Some(thread_id));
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

async fn prepare_quit_resume(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let invalid = || RpcError::with_code("Invalid quit resume request.", "INVALID_INPUT");
    let ids = payload["threadIds"]
        .as_array()
        .filter(|ids| !ids.is_empty() && ids.len() <= 256)
        .ok_or_else(invalid)?;
    let prompt = payload["continuationPrompt"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= 2000)
        .ok_or_else(invalid)?;
    let mut seen = HashSet::new();
    let mut threads = Vec::new();
    for id in ids {
        let id = id
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(invalid)?;
        if seen.insert(id) {
            if let Some(turn) = state.turn_runtime.active_turn_id(id).await {
                threads.push(json!({"threadId": id, "turnId": turn}));
            }
        }
    }
    let path = state.config.state_dir.join("quit-resume.json");
    let recorded_at = now_iso();
    let record = json!({
        "version": 1, "recordId": Uuid::new_v4().to_string(), "recordedAt": recorded_at,
        "continuationPrompt": prompt, "threads": threads,
    })
    .to_string();
    crate::keybindings::write_file_atomically(&path, record.as_bytes())
        .map_err(|e| RpcError::new(format!("Cannot save quit resume record: {e}")))?;
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        if tokio::fs::read_to_string(&path).await.as_deref().ok() == Some(record.as_str()) {
            let _ = tokio::fs::remove_file(path).await;
        }
    });
    let mut recorded = Vec::new();
    for thread in threads {
        let id = thread["threadId"].as_str().unwrap();
        if state
            .turn_runtime
            .cancel_matching_turn(state, id, thread["turnId"].as_str())
            .await
        {
            recorded.push(thread["threadId"].clone());
        }
    }
    Ok(json!({"recordedThreadIds": recorded, "recordedAt": recorded_at}))
}

/// Claim before accepting RPCs. A later launch must never replay the same continuation.
pub async fn resume_after_quit(state: &AppState) {
    let path = state.config.state_dir.join("quit-resume.json");
    let claimed = path.with_extension(format!("{}.claimed", Uuid::new_v4()));
    if let Err(error) = std::fs::rename(&path, &claimed) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(%error, "Cannot claim quit resume record");
        }
        return;
    }
    let record = std::fs::read(&claimed)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let _ = std::fs::remove_file(claimed);
    let Some(record) = record.filter(|r| r["version"] == 1) else {
        return;
    };
    let Some(prompt) = record["continuationPrompt"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= 2000)
    else {
        return;
    };
    let Some(threads) = record["threads"].as_array().filter(|a| a.len() <= 256) else {
        return;
    };
    let Some(record_id) = record["recordId"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return;
    };
    let mut seen = HashSet::new();
    for entry in threads {
        let Some(id) = entry["threadId"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if !seen.insert(id) || !can_resume_after_quit(state, id, &entry["turnId"]) {
            continue;
        }
        let key = format!("quit-resume:{record_id}:{id}");
        let command = json!({
            "type": "thread.turn.start", "commandId": key, "threadId": id,
            "message": {"messageId": key, "text": prompt}, "dispatchOrigin": "automation",
        });
        if dispatch_command(Arc::new(state.clone()), command)
            .await
            .is_err()
        {
            tracing::warn!("Failed to resume a chat after quit");
        }
    }
}

fn can_resume_after_quit(state: &AppState, id: &str, turn_id: &Value) -> bool {
    let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) else {
        return false;
    };
    let Ok(Some(thread)) = db.get_thread_shell_json(id) else {
        return false;
    };
    let Some(project) = thread["projectId"].as_str() else {
        return false;
    };
    thread["archivedAt"].is_null()
        && turn_id.is_string()
        && thread["latestTurn"]["turnId"] == *turn_id
        && matches!(
            thread["latestTurn"]["state"].as_str(),
            Some("running" | "interrupted")
        )
        && matches!(db.get_project_json(project), Ok(Some(_)))
}

fn provider_delivery(state: &AppState, method: &str, payload: &Value) -> Result<Value, RpcError> {
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable."))?
        .lock()
        .map_err(|_| RpcError::new("Database lock failed."))?;
    let thread = payload["threadId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if method == "orchestration.listProviderDeliveryBlockers" {
        if payload.get("threadId").is_some() && thread.is_none() {
            return Err(RpcError::with_code("Invalid threadId.", "INVALID_INPUT"));
        }
        let limit = payload["limit"].as_i64().unwrap_or(50);
        return db
            .provider_delivery_blockers(thread, limit)
            .map(Value::Array)
            .map_err(|e| RpcError::new(e.to_string()));
    }
    let (Some(seq), Some(thread), Some(expected), Some(outcome)) = (
        payload["eventSequence"].as_i64().filter(|n| *n >= 0),
        thread,
        payload["expectedState"]
            .as_str()
            .filter(|s| matches!(*s, "dead" | "uncertain")),
        payload["outcome"]
            .as_str()
            .filter(|s| matches!(*s, "accepted" | "safe_retry" | "abandon")),
    ) else {
        return Err(RpcError::with_code(
            "Invalid delivery reconciliation.",
            "INVALID_INPUT",
        ));
    };
    let note = payload["note"].as_str().map(str::trim);
    if payload.get("note").is_some()
        && !note.is_some_and(|s| !s.is_empty() && s.chars().count() <= 2000)
    {
        return Err(RpcError::with_code(
            "Invalid reconciliation note.",
            "INVALID_INPUT",
        ));
    }
    db.record_provider_delivery_reconciliation(
        &Uuid::new_v4().to_string(),
        seq,
        thread,
        expected,
        outcome,
        "operator",
        note,
    )
    .map_err(|e| RpcError::new(e.to_string()))?
    .ok_or_else(|| {
        RpcError::with_code(
            "Provider delivery no longer matches the requested thread and blocking state.",
            "PROVIDER_DELIVERY_RECONCILIATION_CONFLICT",
        )
    })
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

/// Per-client checks a scoped request needs before its handler runs: an existing thread or
/// project it names must belong to the caller (see `client_access`).
fn require_scoped_items(
    state: &AppState,
    scope: &str,
    method: &str,
    payload: &Value,
) -> Result<(), RpcError> {
    let thread_id = payload.get("threadId").and_then(Value::as_str);
    let model = || crate::client_access::ClientReadModel::load(state);
    let checked = match method {
        "orchestration.getThreadTranscript"
        | "orchestration.getTurnDiff"
        | "orchestration.getFullThreadDiff"
        | "orchestration.getInlineVisual"
        | "orchestration.listProviderDeliveryBlockers"
        | "orchestration.reconcileProviderDelivery"
        | "orchestration.regenerateThreadTitle"
        | "orchestration.loadProjectImportHistory" => Some(
            crate::client_access::require_client_thread(&model(), scope, thread_id),
        ),
        "orchestration.importThread" => {
            let model = model();
            Some(
                crate::client_access::require_client_thread(&model, scope, thread_id).and_then(
                    |()| {
                        crate::client_access::require_client_project(
                            &model,
                            scope,
                            payload.get("projectId").and_then(Value::as_str),
                        )
                    },
                ),
            )
        }
        "orchestration.settleTurnDispatch" => {
            let command = payload.get("command").unwrap_or(payload);
            Some(
                if crate::client_access::client_may_run_command(scope, command, &model()) {
                    Ok(())
                } else {
                    Err(crate::client_access::item_denied())
                },
            )
        }
        // Every other method names no thread or project of its own to check.
        _ => None,
    };
    checked.unwrap_or(Ok(()))
}

/// `handle` for a request from `scope`, the calling client on a client-scoped server
/// (`None` on an unscoped server, which keeps every path below unchanged).
pub async fn handle_with_scope(
    state: Arc<AppState>,
    method: &str,
    payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
    scope: Option<String>,
) -> RpcOutcome {
    if let Some(scope) = scope.as_deref() {
        if let Err(err) = require_scoped_items(&state, scope, method, &payload) {
            return RpcOutcome::Unary(Err(err));
        }
    }
    let scope_snapshot = |snapshot: Value| match scope.as_deref() {
        Some(scope) => crate::client_access::scope_snapshot_to_client(snapshot, scope),
        None => snapshot,
    };
    match method {
        "orchestration.dispatchCommand" => {
            let command = on_server_time(payload);
            RpcOutcome::Unary(dispatch_command_scoped(state, command, scope.as_deref()).await)
        }
        "orchestration.getSnapshot" => {
            let snapshot = snapshot_off_thread(&state, |state| build_snapshot(state, false)).await;
            RpcOutcome::Unary(snapshot.map(scope_snapshot))
        }
        "orchestration.getShellSnapshot" => {
            let snapshot = snapshot_off_thread(&state, |state| build_snapshot(state, true)).await;
            RpcOutcome::Unary(snapshot.map(scope_snapshot))
        }
        "orchestration.getThreadDetailSnapshot" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(scope) = scope.as_deref() {
                let model = crate::client_access::ClientReadModel::load(&state);
                if !model.owns_thread(scope, thread_id) {
                    return RpcOutcome::Unary(Ok(Value::Null));
                }
            }
            let id = thread_id.to_string();
            RpcOutcome::Unary(
                snapshot_off_thread(&state, move |state| {
                    build_thread_detail_snapshot(state, &id)
                })
                .await,
            )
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
                Ok(db) => db.search_thread_messages_for_owner(&tokens, limit, scope.as_deref()),
                Err(_) => {
                    return RpcOutcome::Unary(Err(RpcError::new("Saint database is unavailable.")));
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
            RpcOutcome::Unary(turn_diff::load(&state, &payload).await)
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
            let thread = thread_filter.map(ToString::to_string);
            let replayed = snapshot_off_thread(&state, move |state| {
                replay_events(state, from_seq, thread.as_deref())
            })
            .await;
            RpcOutcome::Unary(match (scope.as_deref(), replayed) {
                (Some(scope), Ok(Value::Array(events))) => {
                    let model = crate::client_access::ClientReadModel::load(&state);
                    let mut keep = crate::client_access::ClientEventFilter::new(&model, scope);
                    Ok(Value::Array(
                        events.into_iter().filter(|ev| keep.keep(ev)).collect(),
                    ))
                }
                (_, other) => other,
            })
        }
        "orchestration.getInlineVisual" => RpcOutcome::Unary(read_inline_visual(&state, &payload)),
        "orchestration.subscribeDomainEvents" => match scope {
            None => {
                spawn_broadcast_stream(state.events.orchestration.subscribe(), request_id, out_tx)
            }
            Some(scope) => {
                // Subscribe before reading the read model, so every creation is either in the
                // seed or still ahead in the stream.
                let mut rx = state.events.orchestration.subscribe();
                let model = crate::client_access::ClientReadModel::load(&state);
                let mut keep = crate::client_access::ClientEventFilter::new(&model, &scope);
                RpcOutcome::Stream(tokio::spawn(async move {
                    loop {
                        match rx.recv().await {
                            Ok(ev) => {
                                if !keep.keep(&ev) {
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
                }))
            }
        },
        "orchestration.subscribeShell" => {
            // Subscribe BEFORE reading snapshot so no shell mutations are missed in the gap.
            let mut rx = state.events.orchestration_shell.subscribe();
            let mut shell_filter = scope.as_deref().map(|scope| {
                let model = crate::client_access::ClientReadModel::load(&state);
                crate::client_access::ClientShellFilter::new(&model, scope)
            });
            let snapshot =
                match snapshot_off_thread(&state, |state| build_snapshot(state, true)).await {
                    Ok(snapshot) => scope_snapshot(snapshot),
                    Err(error) => return RpcOutcome::Unary(Err(error)),
                };
            let snap_seq = snapshot["snapshotSequence"].as_i64().unwrap_or(0);
            let handle = tokio::spawn(async move {
                let mut item = json!({ "kind": "snapshot" });
                item["snapshot"] = snapshot;
                if out_tx
                    .send(encode_chunk(&request_id, item))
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
                            let ev = match shell_filter.as_mut() {
                                Some(filter) => match filter.filter(ev) {
                                    Some(ev) => ev,
                                    None => continue,
                                },
                                None => ev,
                            };
                            if out_tx.send(encode_chunk(&request_id, ev)).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let err = RpcError::with_code(
                                "Orchestration shell stream overflowed; re-subscribing required.",
                                "ORCHESTRATION_STREAM_OVERFLOW",
                            )
                            .with_retry_after(250);
                            let _ = out_tx
                                .send(crate::rpc_ws::encode_exit_err(&request_id, &err))
                                .await;
                            break;
                        }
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

            if let Some(scope) = scope.as_deref() {
                let model = crate::client_access::ClientReadModel::load(&state);
                if !model.owns_thread(scope, &thread_id) {
                    return RpcOutcome::Unary(Err(RpcError::with_code(
                        format!("Thread detail snapshot not found for thread {thread_id}."),
                        "THREAD_SNAPSHOT_NOT_FOUND",
                    )));
                }
            }
            // Subscribe BEFORE reading snapshot/replay so zero live events are dropped.
            let mut rx = state.events.orchestration.subscribe();
            // A small gap is replayed; the whole thread is read only when that cannot do.
            let id = thread_id.clone();
            let start = snapshot_off_thread(&state, move |state| {
                let gap = match after_sequence {
                    Some(cursor) => thread_gap_after(state, &id, cursor)?,
                    None => None,
                };
                if let Some((sequence, gap)) = gap {
                    let items = if gap.is_empty() {
                        Vec::new()
                    } else if batch_replay {
                        vec![json!({ "kind": "replay", "events": gap })]
                    } else {
                        gap.into_iter()
                            .map(|ev| json!({ "kind": "event", "event": ev }))
                            .collect()
                    };
                    return Ok((sequence, items));
                }
                let snap = build_thread_detail_snapshot(state, &id)?;
                if snap.is_null() {
                    return Err(RpcError::with_code(
                        format!("Thread not found: {id}"),
                        "THREAD_SNAPSHOT_NOT_FOUND",
                    ));
                }
                let sequence = snap["snapshotSequence"].as_i64().unwrap_or(0);
                let mut item = json!({ "kind": "snapshot" });
                item["snapshot"] = snap;
                Ok((sequence, vec![item]))
            })
            .await;
            let (high_water, initial_items): (i64, Vec<Value>) = match start {
                Ok(start) => start,
                Err(error) => return RpcOutcome::Unary(Err(error)),
            };

            let lease_state = state.clone();
            let handle = tokio::spawn(async move {
                // An open side chat stays active while it streams (TS view tracking).
                let _view_lease = sidechat::SidechatViewLease::begin(lease_state, &thread_id);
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
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let err = RpcError::with_code(
                                "Orchestration shell stream overflowed; re-subscribing required.",
                                "ORCHESTRATION_STREAM_OVERFLOW",
                            )
                            .with_retry_after(250);
                            let _ = out_tx
                                .send(crate::rpc_ws::encode_exit_err(&request_id, &err))
                                .await;
                            break;
                        }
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
            RpcOutcome::Unary(super::project_import::import_thread(&state, &payload).await)
        }
        "orchestration.listProjectImports" => RpcOutcome::Unary(
            super::project_import::list_project_imports(state, payload, scope).await,
        ),
        "orchestration.importProject" => {
            RpcOutcome::Unary(super::project_import::import_project(state, payload, scope).await)
        }
        "orchestration.loadProjectImportHistory" => RpcOutcome::Unary(
            super::project_import::load_project_import_history(state, payload).await,
        ),
        "orchestration.listProviderDeliveryBlockers"
        | "orchestration.reconcileProviderDelivery" => {
            let result = provider_delivery(&state, method, &payload);
            RpcOutcome::Unary(match (scope.as_deref(), result) {
                (Some(scope), Ok(Value::Array(blockers)))
                    if method == "orchestration.listProviderDeliveryBlockers" =>
                {
                    let model = crate::client_access::ClientReadModel::load(&state);
                    Ok(Value::Array(
                        blockers
                            .into_iter()
                            .filter(|b| {
                                b["threadId"]
                                    .as_str()
                                    .is_some_and(|tid| model.owns_thread(scope, tid))
                            })
                            .collect(),
                    ))
                }
                (_, other) => other,
            })
        }
        "orchestration.prepareQuitResume" => {
            let mut payload = payload;
            if let Some(scope) = scope.as_deref() {
                // A scoped client records only its own chats; others' turns are left running.
                let model = crate::client_access::ClientReadModel::load(&state);
                if let Some(ids) = payload.get_mut("threadIds").and_then(Value::as_array_mut) {
                    ids.retain(|id| id.as_str().is_some_and(|tid| model.owns_thread(scope, tid)));
                }
            }
            RpcOutcome::Unary(prepare_quit_resume(&state, &payload).await)
        }
        "orchestration.repairState" => {
            if let Some(db_path) = state.db_path.clone() {
                let replayed = tokio::task::spawn_blocking(move || {
                    crate::orchestration_routes::replay_snapshot_from_sqlite(&db_path)
                })
                .await;
                match replayed {
                    Ok(replayed) => *state.orchestration.lock().await = replayed,
                    Err(error) => return RpcOutcome::Unary(Err(snapshot_error(error))),
                }
            }
            let snapshot = snapshot_off_thread(&state, |state| build_snapshot(state, false)).await;
            RpcOutcome::Unary(snapshot.map(scope_snapshot))
        }
        "orchestration.settleTurnDispatch" => {
            RpcOutcome::Unary(handle_settle_turn_dispatch(&state, &payload))
        }
        "orchestration.regenerateThreadTitle" => {
            RpcOutcome::Unary(first_turn_names::regenerate(&state, &payload).await)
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

/// How a message's attachments, skills or mentions are stored; none is no value.
fn saved_list(items: &[Value]) -> Option<String> {
    (!items.is_empty()).then(|| json!(items).to_string())
}

/// An edit sends only the new text. The message keeps its attachments, and the skills and mentions
/// the new text still names.
fn keep_message_context(payload: &mut Value, original: &Value, message_id: &str) {
    let text = ["/message/text", "/text", "/prompt"]
        .iter()
        .find_map(|path| payload.pointer(path).and_then(Value::as_str))
        .unwrap_or_default()
        .to_string();
    let named = |item: &&Value| {
        let names: Vec<&str> = ["name", "label", "path", "id"]
            .iter()
            .filter_map(|field| item[*field].as_str())
            .collect();
        names.is_empty() || names.iter().any(|name| text.contains(name))
    };
    let kept = |field: &str| -> Vec<Value> {
        let items = original[field].as_array().into_iter().flatten();
        items.filter(named).cloned().collect()
    };
    let mut message = json!({
        "messageId": message_id,
        "attachments": original["attachments"].as_array().cloned().unwrap_or_default(),
        "skills": kept("skills"),
        "mentions": kept("mentions"),
    });
    for (field, value) in payload["message"].as_object().into_iter().flatten() {
        message[field] = value.clone();
    }
    message["text"] = json!(text);
    payload["message"] = message;
}

/// What a turn gives its provider of a message's attachments.
#[derive(Default)]
struct AttachmentInputs {
    images: Vec<(PathBuf, String)>,
    /// How the prompt names each attached file that is not an image.
    file_lines: Vec<String>,
    paths: Vec<PathBuf>,
    managed_ids: Vec<String>,
}

impl AttachmentInputs {
    fn read(attachments_dir: &Path, attachments: &[Value]) -> Result<Self, RpcError> {
        let mut inputs = Self::default();
        for att in attachments {
            if att["type"] == "assistant-selection" {
                continue;
            }
            let Some(id) = att["id"].as_str() else {
                continue;
            };
            let name = att["name"].as_str().unwrap_or("attachment");
            let Some(path) = find_attachment_path(attachments_dir, id) else {
                return Err(RpcError::with_code(
                    format!("Attachment '{name}' ({id}) could not be found on disk."),
                    "ATTACHMENT_NOT_FOUND",
                ));
            };
            if id.starts_with("att_v2_") {
                inputs.managed_ids.push(id.to_string());
            }
            let mime = att["mimeType"].as_str().map_or_else(
                || {
                    mime_guess::from_path(&path)
                        .first_or_octet_stream()
                        .to_string()
                },
                ToString::to_string,
            );
            inputs.paths.push(path.clone());
            // Every provider takes images as they are.
            if att["type"] == "image" || mime.starts_with("image/") {
                inputs.images.push((path, mime));
                continue;
            }
            let size_bytes = att["sizeBytes"]
                .as_u64()
                .unwrap_or_else(|| std::fs::metadata(&path).map_or(0, |m| m.len()));
            inputs.file_lines.push(format!(
                "- name={} mime={mime} bytes={size_bytes} path={}",
                json!(name),
                path.display()
            ));
        }
        Ok(inputs)
    }
}

fn append_attached_files(prompt: &mut String, file_lines: &[String]) {
    if file_lines.is_empty() {
        return;
    }
    if !prompt.is_empty() {
        prompt.push_str("\n\n");
    }
    prompt.push_str("<attached_files>\n");
    prompt.push_str(&file_lines.join("\n"));
    prompt.push_str("\n</attached_files>");
}

struct LiveTurnRequest {
    state: Arc<AppState>,
    thread_id: String,
    turn_id: String,
    command_id: Option<String>,
    model_selection: Value,
    runtime_mode: String,
    interaction_mode: String,
    prompt: String,
    /// What the agent has to know besides a native command, which has to be the whole prompt.
    aside: Option<String>,
    image_attachments: Vec<(PathBuf, String)>,
    all_attachment_paths: Vec<PathBuf>,
    cwd: Option<String>,
    additional_directories: Vec<String>,
    /// When the turn's row was created.
    requested_at: String,
    /// The turn ends only when its background tasks have, because something acts on its result.
    waits_for_tasks: bool,
    /// The Claude process that started this turn by itself, to report on a background task or to
    /// ask for one. Such a turn has no prompt.
    woken: Option<Box<claude_live::ClaudeProcess>>,
}

impl LiveTurnRequest {
    /// The thread and the settings of this turn, for what Claude does after it.
    fn without_prompt(&self) -> Self {
        Self {
            state: self.state.clone(),
            thread_id: self.thread_id.clone(),
            turn_id: self.turn_id.clone(),
            command_id: None,
            model_selection: self.model_selection.clone(),
            runtime_mode: self.runtime_mode.clone(),
            interaction_mode: self.interaction_mode.clone(),
            prompt: String::new(),
            aside: None,
            image_attachments: Vec::new(),
            all_attachment_paths: Vec::new(),
            cwd: self.cwd.clone(),
            additional_directories: self.additional_directories.clone(),
            requested_at: self.requested_at.clone(),
            waits_for_tasks: false,
            woken: None,
        }
    }
}

fn project_folders(
    kind: &str,
    root: &str,
    folders: Option<&Value>,
) -> Result<Vec<String>, RpcError> {
    let Some(folders) = folders else {
        return Ok(Vec::new());
    };
    let reject = |reason| RpcError::with_code(reason, "ORCHESTRATION_COMMAND_REJECTED");
    let folders = folders
        .as_array()
        .ok_or_else(|| reject("Expected a list of additional folders."))?;
    if folders.is_empty() {
        return Ok(Vec::new());
    }
    if kind != "project" || folders.len() > 16 {
        return Err(reject(
            "Only ordinary projects can have up to 16 additional folders.",
        ));
    }
    let primary = crate::client_access::canonicalize_path(Path::new(root));
    let mut paths: Vec<PathBuf> = Vec::new();
    for value in folders {
        let path = Path::new(value.as_str().unwrap_or("").trim());
        if !path.is_absolute() || !path.is_dir() {
            return Err(reject(
                "Additional folders must be existing absolute directories.",
            ));
        }
        let path =
            std::fs::canonicalize(path).map_err(|_| reject("Cannot resolve additional folder."))?;
        let path = PathBuf::from(normalize_display_path(&path));
        if std::iter::once(&primary).chain(&paths).any(|other| {
            crate::client_access::is_path_within(other, &path)
                || crate::client_access::is_path_within(&path, other)
        }) {
            return Err(reject(
                "Duplicate or nested additional folders are not allowed.",
            ));
        }
        paths.push(path);
    }
    Ok(paths.iter().map(|p| normalize_display_path(p)).collect())
}

fn thread_folders(state: &AppState, thread_id: &str) -> Result<Vec<String>, RpcError> {
    let Some(db) = &state.db else {
        return Ok(Vec::new());
    };
    let db = db
        .lock()
        .map_err(|_| RpcError::new("Database unavailable."))?;
    let Some(thread) = db
        .get_thread_shell_json(thread_id)
        .map_err(|e| RpcError::new(e.to_string()))?
    else {
        return Ok(Vec::new());
    };
    let Some(project) = db
        .get_project_json(thread["projectId"].as_str().unwrap_or_default())
        .map_err(|e| RpcError::new(e.to_string()))?
    else {
        return Ok(Vec::new());
    };
    drop(db);
    let folders = project_folders(
        "project",
        project["workspaceRoot"].as_str().unwrap_or_default(),
        project.get("additionalFolders"),
    )?;
    if !folders.is_empty()
        && thread["worktreePath"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    {
        return Err(RpcError::with_code(
            "Multi-folder projects do not support worktrees.",
            "ORCHESTRATION_COMMAND_REJECTED",
        ));
    }
    Ok(folders)
}

pub(crate) fn normalize_display_path(p: &Path) -> String {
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

pub(crate) fn resolve_configured_binary(
    state: &AppState,
    provider: &str,
    instance_id: &str,
) -> Option<(PathBuf, String)> {
    let settings = load_settings(state);
    let inst_bin = settings
        .pointer(&format!(
            "/providerInstances/{instance_id}/config/binaryPath"
        ))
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

    // An OpenCode server that Saint does not start needs no CLI here.
    let external = provider == "opencode"
        && opencode::Account::external(&settings, instance_id).is_some();
    resolve_binary_path(requested)
        .or_else(|| external.then(|| PathBuf::from(requested)))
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
    native_session_id(provider, &cursor)
}

/// The provider's own conversation id in a saved resume cursor. Cursors written by the
/// TypeScript server are read too: Claude's has the id under `resume` and Saint's own thread id
/// under `threadId`.
pub(crate) fn native_session_id(provider: &str, cursor: &Value) -> Option<String> {
    let keys: &[&str] = match provider {
        "claudeAgent" => &["resume", "sessionId"],
        "codex" => &["threadId"],
        "antigravity" => &["sessionId", "conversationId", "providerThreadId", "id"],
        "opencode" => &["openCodeSessionId", "sessionId"],
        _ => &["sessionId"],
    };
    std::iter::once(cursor.as_str())
        .chain(keys.iter().map(|key| cursor[*key].as_str()))
        .flatten()
        .map(str::trim)
        .find(|id| !id.is_empty())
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
            "claudeAgent" => json!({ "resume": session_id }),
            _ => json!({ "sessionId": session_id }),
        };
        if let Ok(guard) = db.lock() {
            // A cursor of the same conversation may hold more than its id.
            let known = guard.get_provider_session_binding(thread_id).ok().flatten();
            let same = known.is_some_and(|(saved, cursor)| {
                saved == provider
                    && native_session_id(provider, &cursor).as_deref() == Some(session_id.trim())
            });
            let cursor = (!same).then(|| cursor.to_string());
            let _ = guard.upsert_provider_session_runtime(
                thread_id,
                provider,
                Some(instance_id),
                runtime_mode,
                "running",
                cursor.as_deref(),
                None,
                &now_iso(),
            );
        }
    }
}

/// Publishes the whole task list a provider reported.
pub(crate) fn emit_tasks(state: &AppState, thread_id: &str, turn_id: &str, tasks: Value) {
    use crate::task_lists::{KIND, SUMMARY};
    emit_activity(state, thread_id, turn_id, "info", KIND, SUMMARY, tasks);
}

fn emit_tool_row(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    row: crate::tool_rows::ToolRow,
) {
    emit_activity(state, thread_id, turn_id, "tool", row.kind, &row.summary, row.payload);
}

pub(crate) fn emit_activity(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    tone: &str,
    kind: &str,
    summary: &str,
    payload_val: Value,
) {
    let act_id = Uuid::new_v4().to_string();
    let created_at = now_iso();
    emit_activity_record(
        state,
        thread_id,
        Some(turn_id).filter(|id| !id.is_empty()),
        &act_id,
        &created_at,
        tone,
        kind,
        summary,
        payload_val,
    );
}

/// Quiet `turn.started` lifecycle row: records the model the turn ran on so the
/// transcript can mark model changes and time the turn (same shape as the TS server).
fn emit_turn_started_activity(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    provider: &str,
    model: Option<&str>,
) {
    crate::proposed_plans::mark_implemented(state, thread_id, turn_id);
    let model = model.map(str::trim).filter(|m| !m.is_empty());
    if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
        crate::runtime_journal::record_turn_started(&db, thread_id, turn_id, &now_iso(), model);
    }
    let Some(model) = model else {
        return;
    };
    emit_activity(
        state,
        thread_id,
        turn_id,
        "info",
        "turn.started",
        "Turn started",
        json!({ "model": model, "provider": provider }),
    );
}

/// Claude ends every turn with a `result`. Output that stops without one was cut short,
/// whatever the exit code says.
fn claude_was_cut_off(accounting: Option<&Value>) -> bool {
    accounting.is_some_and(|fields| fields["claudeResultObserved"] == false)
}

/// Something outside Saint ended the process with SIGINT or SIGTERM, which is not a crash.
fn was_asked_to_stop(status: std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return matches!(signal, 2 | 15);
    }
    matches!(status.code(), Some(130 | 143))
}

/// Terminal `turn.completed` lifecycle row. The web reads its `state` for the turn's
/// outcome, its `totalCostUsd` for the thread cost, and its `errorMessage` for the failure
/// reason. `accounting` holds Claude's token and cost fields, which token stats read. `turn_state` is the projected turn state (`completed`/`error`/`interrupted`).
fn turn_completed_activity(
    provider: &str,
    turn_state: &str,
    accounting: Option<Value>,
    error_message: Option<&str>,
) -> (&'static str, &'static str, Value) {
    let (state, tone, summary) = match turn_state {
        "error" => ("failed", "error", "Turn failed"),
        "interrupted" => ("interrupted", "info", "Turn interrupted"),
        _ => ("completed", "info", "Turn completed"),
    };
    let mut payload = json!({ "state": state });
    if provider == "claudeAgent" {
        payload["provider"] = json!(provider);
    }
    if let (Some(Value::Object(fields)), Some(payload)) = (accounting, payload.as_object_mut()) {
        payload.extend(fields);
    }
    if state == "failed" {
        if let Some(msg) = error_message.map(str::trim).filter(|m| !m.is_empty()) {
            payload["errorMessage"] = json!(msg);
        }
    }
    (tone, summary, payload)
}

fn emit_turn_completed_activity(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    provider: &str,
    turn_state: &str,
    accounting: Option<Value>,
    error_message: Option<&str>,
) {
    let (tone, summary, payload) =
        turn_completed_activity(provider, turn_state, accounting, error_message);
    emit_activity(
        state,
        thread_id,
        turn_id,
        tone,
        "turn.completed",
        summary,
        payload,
    );
}

/// Upserts one reasoning row; repeated ids replace the row in SQLite and in the web store.
fn emit_reasoning_activity(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    row: &crate::provider_runtime::ReasoningActivity,
) {
    emit_activity_record(
        state,
        thread_id,
        Some(turn_id),
        &row.id,
        &row.created_at,
        crate::provider_runtime::REASONING_ACTIVITY_TONE,
        crate::provider_runtime::REASONING_ACTIVITY_KIND,
        crate::provider_runtime::REASONING_ACTIVITY_SUMMARY,
        row.payload.clone(),
    );
}

#[allow(clippy::too_many_arguments)]
fn emit_activity_record(
    state: &AppState,
    thread_id: &str,
    turn_id: Option<&str>,
    act_id: &str,
    created_at: &str,
    tone: &str,
    kind: &str,
    summary: &str,
    payload_val: Value,
) {
    if let Some(db) = &state.db {
        if let Ok(guard) = db.lock() {
            let _ = guard.insert_thread_activity(
                act_id,
                thread_id,
                turn_id,
                tone,
                kind,
                summary,
                &payload_val.to_string(),
                None,
                created_at,
            );
            crate::runtime_journal::record_activity(
                &guard,
                thread_id,
                turn_id,
                created_at,
                kind,
                summary,
                &payload_val,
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

struct ClaudeOpenCalls<'a> {
    main: &'a crate::tool_rows::ClaudeCalls,
    children: &'a native_subagents::ChildConversationStreams,
    agents: &'a native_subagents::ClaudeAgentIds,
}

impl ClaudeOpenCalls<'_> {
    fn find(
        &self,
        matches: impl Fn(&crate::tool_rows::ClaudeCalls) -> bool,
    ) -> Option<crate::claude_notices::Caller> {
        use crate::claude_notices::Caller;
        if matches(self.main) {
            return Some(Caller::Main);
        }
        self.children.caller(matches).map(Caller::Child)
    }
}

impl crate::claude_notices::OpenCalls for ClaudeOpenCalls<'_> {
    fn by_id(&self, tool_use_id: &str) -> Option<crate::claude_notices::Caller> {
        self.find(|calls| calls.has(self.agents.current_call(tool_use_id)))
    }

    fn by_description(&self, description: &str) -> Option<crate::claude_notices::Caller> {
        self.find(|calls| calls.describes(description))
    }

    fn input(&self, tool_use_id: &str) -> Option<&Value> {
        let id = self.agents.current_call(tool_use_id);
        let call = self.main.call(id).or_else(|| self.children.call(id));
        call.map(|(_, input)| input)
    }
}

/// A turn that continues the compacted copy of its conversation.
struct ClaudeCopySwap {
    copy: claude_compaction::Ready,
    original: Option<String>,
    cache: Option<Value>,
    agents: native_subagents::ClaudeAgentIds,
    /// Claude opened the copy.
    taken: bool,
}

impl ClaudeCopySwap {
    fn save(req: &LiveTurnRequest, instance_id: &str, session_id: &str) {
        let (state, thread) = (&req.state, &req.thread_id);
        save_persisted_resume_id(state, thread, "claudeAgent", instance_id, &req.runtime_mode, session_id);
    }

    /// From now on the thread's conversation is the copy.
    fn take(&mut self, req: &LiveTurnRequest, instance_id: &str) {
        self.taken = true;
        self.copy.keep();
        Self::save(req, instance_id, &self.copy.copy_id);
        let compactions = &req.state.claude_processes.compactions;
        compactions.reset(&req.thread_id, self.copy.after);
        emit_notice(req, crate::claude_notices::compacted(json!({ "state": "compacted" })));
    }

    /// The conversation as it was before the copy.
    fn undo(self, req: &LiveTurnRequest, instance_id: &str) -> (Option<String>, Option<Value>, native_subagents::ClaudeAgentIds) {
        if let Some(original) = self.original.as_deref().filter(|_| self.taken) {
            Self::save(req, instance_id, original);
        }
        (self.original, self.cache, self.agents)
    }
}

fn emit_notice(req: &LiveTurnRequest, notice: crate::claude_notices::Notice) {
    let id = notice.id.map_or_else(
        || Uuid::new_v4().to_string(),
        |id| format!("{}:{}:{id}", req.thread_id, req.turn_id),
    );
    emit_activity_record(
        &req.state,
        notice.child.as_deref().unwrap_or(&req.thread_id),
        Some(&req.turn_id),
        &id,
        &now_iso(),
        notice.tone,
        notice.kind,
        &notice.summary,
        notice.payload,
    );
}

/// Shows the Monitor events behind an answer, placed where they happened.
fn emit_monitor_events(
    req: &LiveTurnRequest,
    events: &mut crate::claude_monitor::MonitorEvents,
    init: &Value,
) {
    let transcript = crate::provider_transcripts::resolve_provider_transcript_path(
        "claudeAgent",
        &json!({ "resume": init["session_id"] }),
        &crate::provider_transcripts::homes_from_settings(&load_settings(&req.state)),
        &req.state.config.home_dir,
    );
    let read = transcript.map(|path| events.read(&path));
    for event in read.unwrap_or_default() {
        emit_activity_record(
            &req.state,
            &req.thread_id,
            Some(&req.turn_id),
            &Uuid::new_v4().to_string(),
            &event.created_at,
            if event.detail["outcome"] == "failed" { "error" } else { "info" },
            "runtime.warning",
            "Monitor event",
            json!({
                "message": event.message,
                "detail": event.message,
                "nativeEventType": "monitor_event",
                "data": event.detail,
            }),
        );
    }
}

/// Shows what Claude reports next to its conversation, on the thread it concerns.
fn emit_claude_notice(
    req: &LiveTurnRequest,
    notices: &mut crate::claude_notices::ClaudeNotices,
    calls: &mut crate::tool_rows::ClaudeCalls,
    children: &mut native_subagents::ChildConversationStreams,
    subagents: &mut native_subagents::NativeSubagentMaterializer,
    agents: &native_subagents::ClaudeAgentIds,
    line: &Value,
) {
    let finished = notices
        .finished_subagent(line)
        .map(|(id, status)| (id.to_string(), status));
    let reporter = notices.subagent_of(line).map(str::to_string);
    let open = ClaudeOpenCalls {
        main: calls,
        children,
        agents,
    };
    if let Some(notice) = notices.on_line(line, &open) {
        emit_notice(req, notice);
    }
    let moved = match line["subtype"].as_str() {
        Some("task_started") => line["is_backgrounded"].as_bool(),
        Some("task_updated") => line["patch"]["is_backgrounded"].as_bool(),
        _ => None,
    };
    if let (Some(id), Some(background)) = (notices.subagent_of(line), moved) {
        calls.set_background(id, background);
        children.set_background(id, background);
    }
    // Claude does not forward what a background or resumed subagent was told.
    let started = notices.subagent_of(line).filter(|_| line["subtype"] == "task_started");
    if let Some(id) = started {
        let call = agents.current_call(id);
        let input = calls.call(call).or_else(|| children.call(call));
        let told = match input {
            Some((_, input)) if call != id => &input["message"],
            Some((_, input)) if line["is_backgrounded"] == true => &input["prompt"],
            _ => &Value::Null,
        };
        if let Some(brief) = told.as_str().map(str::to_string) {
            if let Some(child) = subagents.ensure_child(&req.state, id, None, None) {
                subagents.record_brief(&req.state, &child, call, &brief);
            }
        }
        let turn_id = children.turn_of(&subagents.child_thread_id(id)).to_string();
        subagents.begin(&req.state, id, &turn_id);
    }
    // A subagent's task reports that subagent's own usage.
    let usage = crate::token_usage::normalize_claude_token_usage(&line["usage"], None)
        .and_then(|usage| crate::token_usage::context_window_payload(usage, "claudeAgent", None));
    if let (Some(id), Some(usage)) = (&reporter, usage) {
        if let Some(child) = subagents.ensure_child(&req.state, id, None, None) {
            let (kind, summary) = ("context-window.updated", "Claude usage updated");
            emit_activity(&req.state, &child, &req.turn_id, "info", kind, summary, usage);
        }
    }
    if let Some((id, status)) = finished {
        end_claude_subagent(req, subagents, children, &id, status);
        let row = calls
            .agent_finished(&id, status)
            .map(|row| (req.thread_id.clone(), row))
            .or_else(|| children.agent_finished(&id, status));
        if let Some((thread, row)) = row {
            emit_tool_row(&req.state, &thread, &req.turn_id, row);
        }
    }
}

fn end_claude_subagent(
    req: &LiveTurnRequest,
    subagents: &mut native_subagents::NativeSubagentMaterializer,
    children: &mut native_subagents::ChildConversationStreams,
    tool_use_id: &str,
    status: &str,
) {
    native_subagents::end_claude_subagent(
        &req.state,
        subagents,
        children,
        tool_use_id,
        status,
        &emit_activity,
        &emit_reasoning_activity,
        &seal_segment_message,
    );
}

/// Shows a line of Claude that is not part of its main conversation. False when that is all
/// there is to it: a subagent's conversation, or news of a run that is over.
fn route_claude_line(
    req: &LiveTurnRequest,
    work: &mut claude_live::ClaudeWork<'_>,
    line: &mut Value,
) -> bool {
    req.state.shell_outputs.restore(&req.thread_id, line);
    let call = line["tool_use_id"].as_str();
    let call = call.and_then(|id| work.calls.call(id).or_else(|| work.children.call(id)));
    let tool = call.map(|(tool, _)| tool.clone());
    let launched = |task: &str| {
        let db = req.state.db.as_ref()?.lock().ok()?;
        db.launching_call(&req.thread_id, task).ok()?
    };
    if !work.agents.rewrite(line, tool.as_deref(), launched) {
        return false;
    }
    // A subagent's conversation (`parent_tool_use_id`) goes to its child thread.
    if let Some(tool_use_id) = native_subagents::claude_parent_tool_use_id(line) {
        native_subagents::handle_claude_child_line(
            &req.state,
            work.subagents,
            work.children,
            tool_use_id,
            line,
            &emit_delta,
            &emit_activity,
            &emit_reasoning_activity,
            &seal_segment_message,
        );
        return false;
    }
    if matches!(
        line["type"].as_str(),
        Some("system" | "tool_progress" | "tool_use_summary" | "auth_status" | "rate_limit_event")
    ) {
        emit_claude_notice(
            req,
            work.notices,
            work.calls,
            work.children,
            work.subagents,
            work.agents,
            line,
        );
    }
    true
}

/// Writes one stream-json line to Claude.
async fn write_claude_line(
    pipe: &mut tokio::process::ChildStdin,
    line: &str,
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    pipe.write_all(line.as_bytes())
        .await
        .map_err(|error| error.to_string())?;
    pipe.flush().await.map_err(|error| error.to_string())
}

async fn send_task_request(
    pipe: &mut Option<tokio::process::ChildStdin>,
    requests: &mut turn_tasks::ClaudeTasks,
    frame: Option<String>,
) {
    let Some(frame) = frame else { return };
    let sent = match pipe {
        Some(pipe) => write_claude_line(pipe, &frame).await.is_ok(),
        None => false,
    };
    if !sent {
        requests.undelivered(&frame);
    }
}

/// Writes a steer message to Claude's stream-json stdin; its answer is awaited from then on.
async fn write_claude_steer(
    pipe: &mut tokio::process::ChildStdin,
    steer: LiveMessage,
    unanswered: &mut claude_live::Unanswered,
) {
    let line = build_claude_stream_json_user_line(&steer.text, &steer.images);
    if write_claude_line(pipe, &line).await.is_ok() {
        unanswered.sent(&line, steer.waiting_id);
    }
}

/// Shows the waiting messages Claude has read, as `line` tells.
async fn note_claude_reads(
    req: &LiveTurnRequest,
    unanswered: &mut claude_live::Unanswered,
    line: &Value,
) {
    for id in unanswered.read_by(line) {
        waiting_message_read(&req.state, &req.thread_id, &id).await;
    }
}

/// Hands Claude the steers that wait.
async fn deliver_claude_steers(
    steers: &mut mpsc::UnboundedReceiver<LiveMessage>,
    pipe: &mut tokio::process::ChildStdin,
    unanswered: &mut claude_live::Unanswered,
) {
    while let Ok(steer) = steers.try_recv() {
        write_claude_steer(pipe, steer, unanswered).await;
    }
}

/// Closes Claude's input, which lets it report on its background tasks and exit. A steer that
/// was accepted before is still answered first.
async fn close_claude_input(
    pipe: &mut Option<tokio::process::ChildStdin>,
    steers: &mut mpsc::UnboundedReceiver<LiveMessage>,
    tasks: &mut mpsc::UnboundedReceiver<turn_tasks::TaskRequest>,
    unanswered: &mut claude_live::Unanswered,
) {
    steers.close();
    if let Some(pipe) = pipe {
        deliver_claude_steers(steers, pipe, unanswered).await;
    }
    if unanswered.is_empty() {
        *pipe = None;
        tasks.close();
    }
}

/// TypeScript `CLAUDE_CONTEXT_USAGE_TIMEOUT_MS`.
const CLAUDE_CONTEXT_USAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1_000);

/// Asks a live Claude process for its context usage (TypeScript `readClaudeContextUsage` with
/// `detail: "summary"`) and returns the `context-window.updated` payload. Other stdout lines
/// that arrive meanwhile go to `skipped`. `None` on any failure or after the
/// timeout, which never blocks cancellation for longer than that.
async fn read_claude_context_usage<W, R>(
    pipe: &mut W,
    lines: &mut tokio::io::Lines<R>,
    skipped: &mut std::collections::VecDeque<String>,
    timeout: std::time::Duration,
) -> Option<Value>
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncBufRead + Unpin,
{
    let request = json!({ "subtype": "get_context_usage", "detail": "summary" });
    let usage = claude_live::control_request_among(pipe, lines, skipped, request, timeout).await?;
    claude_context_usage_snapshot(&usage)
}

/// A count Claude reported; anything else counts as nothing.
fn rounded(value: &Value) -> u64 {
    value.as_f64().map_or(0, |count| count.round() as u64)
}

/// What fills Claude's context, by kind (TypeScript `mapClaudeContextCategories`).
fn claude_context_categories(usage: &Value) -> Vec<Value> {
    let text = |value: &Value| {
        let text = value.as_str().filter(|text| !text.trim().is_empty());
        text.map(str::to_owned)
    };
    let listed = usage["categories"].as_array().into_iter().flatten();
    listed
        .filter_map(|entry| {
            let mut category =
                json!({ "name": text(&entry["name"])?, "tokens": rounded(&entry["tokens"]) });
            if let Some(kind @ ("used" | "free" | "buffer" | "deferred")) = entry["kind"].as_str() {
                category["kind"] = kind.into();
            }
            if let Some(deferred) = entry["isDeferred"].as_bool() {
                category["isDeferred"] = deferred.into();
            }
            if let Some(color) = text(&entry["color"]) {
                category["color"] = color.into();
            }
            Some(category)
        })
        .collect()
}

/// TypeScript `snapshotFromClaudeContextUsage` without a processed-token total.
fn claude_context_usage_snapshot(usage: &Value) -> Option<Value> {
    let positive = |key: &str| usage[key].as_f64().filter(|v| v.is_finite() && *v > 0.0);
    let total = usage["totalTokens"].as_f64().filter(|v| v.is_finite())?;
    let used = total.round().max(0.0);
    let raw_max = positive("rawMaxTokens");
    let auto_compact = positive("autoCompactThreshold");
    let effective_max = auto_compact.or_else(|| positive("maxTokens")).or(raw_max);
    let mut out = json!({
        "usedTokens": effective_max.map_or(used, |max| used.min(max)) as i64,
        "lastUsedTokens": used as i64,
    });
    if let Some(max) = effective_max {
        out["maxTokens"] = json!(max.round() as i64);
        out["usedPercent"] = json!((used / max * 100.0).min(100.0));
    }
    if let Some(raw) = raw_max {
        out["rawMaxTokens"] = json!(raw.round() as i64);
    }
    if let Some(threshold) = auto_compact {
        out["autoCompactThreshold"] = json!(threshold.round() as i64);
    }
    // TypeScript: the API usage of the last call, and whether Claude compacts on its own
    // (context pressure stays quiet when it does).
    let api = &usage["apiUsage"];
    let count = |key: &str| api[key].as_f64().filter(|v| v.is_finite()).unwrap_or(0.0);
    let input = (count("input_tokens") + count("cache_creation_input_tokens") + count("cache_read_input_tokens"))
        .round()
        .max(0.0) as i64;
    let cached = count("cache_read_input_tokens").round().max(0.0) as i64;
    let output = count("output_tokens").round().max(0.0) as i64;
    for (value, keys) in [
        (input, ["inputTokens", "lastInputTokens"]),
        (cached, ["cachedInputTokens", "lastCachedInputTokens"]),
        (output, ["outputTokens", "lastOutputTokens"]),
    ] {
        if value > 0 {
            for key in keys {
                out[key] = json!(value);
            }
        }
    }
    if let Some(auto) = usage["isAutoCompactEnabled"].as_bool() {
        out["compactsAutomatically"] = json!(auto);
    }
    let categories = claude_context_categories(usage);
    if !categories.is_empty() {
        out["contextCategories"] = json!(categories);
    }
    let listed = |key: &str| usage[key].as_array().map_or(0, Vec::len) as u64;
    for (key, count) in [
        ("mcpToolCount", listed("mcpTools")),
        ("customAgentCount", listed("agents")),
        ("skillCount", rounded(&usage["skills"]["totalSkills"])),
        ("memoryFileCount", listed("memoryFiles")),
    ] {
        if count > 0 {
            out[key] = json!(count);
        }
    }
    out["provider"] = json!("claudeAgent");
    Some(out)
}

/// Writes a finished assistant answer. The caller still publishes it when this fails, so the
/// text is readable now; the turn then ends as failed, because a restart would lose it.
fn save_answer(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    msg_id: &str,
    created_at: &str,
    updated_at: &str,
    text: &str,
) {
    let Some(db) = &state.db else { return };
    let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let saved = db.upsert_thread_message_full(
        thread_id,
        msg_id,
        Some(turn_id),
        "assistant",
        text,
        false,
        None,
        None,
        None,
        "native",
        None,
        None,
        created_at,
        updated_at,
    );
    if let Err(error) = saved {
        tracing::error!(%error, thread_id, turn_id, "Could not save an answer");
        state.turn_runtime.note_unsaved_answer(turn_id, error.to_string());
        return;
    }
    if !text.is_empty() {
        crate::runtime_journal::record_message(&db, thread_id, turn_id, updated_at, msg_id, text);
    }
}

/// Persists a finished assistant answer mid-turn (before a steered follow-up starts).
fn seal_assistant_message(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    msg_id: &str,
    created_at: &str,
    text: &str,
) {
    let updated = now_iso();
    save_answer(state, thread_id, turn_id, msg_id, created_at, &updated, text);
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
            "text": text,
            "turnId": turn_id,
            "streaming": false,
            "source": "native",
            "createdAt": created_at,
            "updatedAt": updated,
        }),
    );
}

fn seal_segment_message(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    sealed: &crate::provider_runtime::SealedSegment,
) {
    seal_assistant_message(
        state,
        thread_id,
        turn_id,
        &sealed.msg_id,
        &sealed.created_at,
        &sealed.text,
    );
}

fn resolve_antigravity_cli_model_label(model: &str, effort: Option<&str>) -> String {
    saint_providers::generic_cli::resolve_antigravity_cli_model_label(model, effort)
}

struct FastToolsMcpTurnConfig {
    state: Arc<AppState>,
    connectors: Vec<(String, String)>,
    url: String,
    token: String,
    /// Saint's MCP servers in Claude's format.
    claude_servers: Option<Value>,
    /// The same as a file, for a Claude that takes them only when it starts.
    temp_config_path: Option<PathBuf>,
    /// The session may write workspace files through Saint tools (`workspace:write`).
    writable: bool,
    /// The turn has the `computer_*` tools.
    computer: bool,
    /// The thread is offered the desktop app's browser.
    browser: bool,
    /// The session runs its commands with `saint_shell`.
    shell: bool,
    /// What the user's settings leave to Claude's own tools.
    rules: crate::agent_gateway::claude_rules::ClaudeRules,
}

impl FastToolsMcpTurnConfig {
    /// Between turns the token of a live Claude process has no turn to act for: requests still
    /// running are cancelled (TypeScript `cancelAgentGatewayTurn`) and it loses write access.
    /// Background tasks keep the workspace files and the connectors until the last one ends.
    fn suspend(&self, tasks_go_on: bool) {
        self.update_grant(|grant| {
            grant.writable &= tasks_go_on;
            if let Some(caller) = &mut grant.caller {
                let turn = caller.turn_id.take();
                caller.background_turn = turn.filter(|_| tasks_go_on);
                caller.workspace_write &= tasks_go_on;
            }
        });
        if !tasks_go_on {
            crate::fast_tools_mcp::cancel_in_flight_requests(&self.token);
        }
    }

    /// Lets this token act for the turn `turn` was prepared for, with that turn's access.
    fn resume_for(&self, turn: &Self) {
        let next = self
            .state
            .fast_tools_grants
            .lock()
            .ok()
            .and_then(|grants| grants.get(&turn.token).cloned());
        if let Some(next) = next {
            self.update_grant(|grant| *grant = next);
        }
    }

    fn update_grant(&self, update: impl FnOnce(&mut crate::fast_tools_mcp::Grant)) {
        if let Ok(mut grants) = self.state.fast_tools_grants.lock() {
            if let Some(grant) = grants.get_mut(&self.token) {
                update(grant);
            }
        }
    }
}

impl Drop for FastToolsMcpTurnConfig {
    fn drop(&mut self) {
        if let Ok(mut grants) = self.state.fast_tools_grants.lock() {
            grants.remove(&self.token);
        }
        // Requests still running for the ended turn are cancelled, like TypeScript's
        // terminal-turn cancellation.
        crate::fast_tools_mcp::cancel_in_flight_requests(&self.token);
        if let Some(path) = self.temp_config_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn prepare_fast_tools_mcp_config(
    provider: &str,
    state: &Arc<AppState>,
    writable: bool,
    cwd: Option<&str>,
    caller: Option<crate::agent_gateway::GatewayCaller>,
    config_file: bool,
) -> Option<FastToolsMcpTurnConfig> {
    let port = state.config.port;
    if port == 0 {
        return None;
    }
    if !matches!(
        provider,
        "claudeAgent" | "codex" | "antigravity" | "opencode"
    ) {
        return None;
    }
    // A turn without an absolute workspace gets no Saint MCP server.
    cwd.filter(|v| std::path::Path::new(v).is_absolute())?;
    let token = Uuid::new_v4().to_string();
    let url = format!("http://127.0.0.1:{port}/mcp");
    let browser = caller.as_ref().is_some_and(|caller| {
        crate::agent_gateway::browser_tools::available(state, &caller.thread_id)
    });
    let computer = caller.as_ref().is_some_and(|caller| {
        let turn = caller.turn_id.as_deref();
        state.computer.is_on(&caller.thread_id, turn)
    });
    let shell = caller.as_ref().is_some_and(|caller| {
        crate::agent_gateway::shell_tool::offered(state, caller)
    });
    let rules = caller.as_ref().filter(|_| provider == "claudeAgent");
    let rules = rules.map(|caller| crate::agent_gateway::claude_rules::of(state, &caller.thread_id));
    let connector_state = super::server_and_provider::mcp::for_thread(
        state,
        caller.as_ref().map(|caller| caller.thread_id.as_str()),
    );
    let connectors = if writable {
        super::server_and_provider::mcp::endpoints(&connector_state)
    } else {
        Vec::new()
    };
    let claude_servers = (provider == "claudeAgent").then(|| {
        let limit = super::server_and_provider::mcp::TOOL_CALL_LIMIT.as_millis() as u64;
        let server = |url: &str| {
            json!({ "type": "http", "url": url, "timeout": limit,
                "headers": { "Authorization": format!("Bearer {token}") } })
        };
        let mut servers = json!({ "saint": server(&url) });
        for (name, endpoint) in &connectors {
            servers[name] = server(endpoint);
        }
        servers
    });
    let temp_config_path = match &claude_servers {
        Some(servers) if config_file => {
            let path =
                std::env::temp_dir().join(format!("saint-fast-tools-mcp-{}.json", Uuid::new_v4()));
            let cfg = json!({ "mcpServers": servers });
            crate::keybindings::write_file_atomically(&path, cfg.to_string().as_bytes()).ok()?;
            Some(path)
        }
        _ => None,
    };
    state.fast_tools_grants.lock().ok()?.insert(
        token.clone(),
        crate::fast_tools_mcp::Grant {
            writable,
            connectors: connectors.clone(),
            code_mode_connectors: super::server_and_provider::mcp::connector_ids(&connector_state),
            desktop: connector_state.connector_desktop.clone(),
            caller,
            provider: Some(provider.to_string()),
        },
    );
    Some(FastToolsMcpTurnConfig {
        state: state.clone(),
        connectors,
        url,
        token: token.to_string(),
        claude_servers,
        temp_config_path,
        writable,
        computer,
        browser,
        shell,
        rules: rules.unwrap_or_default(),
    })
}

fn build_claude_stream_json_user_line(
    prompt: &str,
    image_attachments: &[(PathBuf, String)],
) -> String {
    use base64::Engine as _;
    let mut content: Vec<Value> = Vec::new();
    for (path, mime) in image_attachments {
        let lower_mime = mime.to_ascii_lowercase();
        let supported_media = matches!(
            lower_mime.as_str(),
            "image/png" | "image/jpeg" | "image/jpg" | "image/gif" | "image/webp"
        );
        if supported_media {
            if let Ok(bytes) = std::fs::read(path) {
                let media_type = if lower_mime == "image/jpg" {
                    "image/jpeg"
                } else {
                    lower_mime.as_str()
                };
                let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
                content.push(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": media_type,
                        "data": encoded,
                    }
                }));
                continue;
            }
        }
        content.push(json!({
            "type": "text",
            "text": format!("[Attached image: {}]", path.display()),
        }));
    }
    let text_body = if prompt.trim().is_empty() && !image_attachments.is_empty() {
        "Please inspect the attached image(s)."
    } else {
        prompt
    };
    content.push(json!({ "type": "text", "text": text_body }));
    let msg = json!({
        "type": "user",
        // Its result names the messages it answers.
        "uuid": Uuid::new_v4(),
        "message": {
            "role": "user",
            "content": content,
        }
    });
    format!("{msg}\n")
}

/// Shows summaries of the model's thinking.
const THINKING_DISPLAY_FLAG: &str = "--thinking-display";
/// Sends what a subagent writes and thinks, not only the tools it calls.
const SUBAGENT_TEXT_FLAG: &str = "--forward-subagent-text";
/// Keeps the folder and git state out of the system prompt, so that Claude's rules, tools and
/// Saint's policy are read from the cache in every new chat instead of being paid for again.
const STABLE_PROMPT_FLAG: &str = "--exclude-dynamic-system-prompt-sections";
/// Tools Claude loads into every session that do nothing in Saint: it does not show reported
/// findings (without the tool Claude writes them as text), and it has its own list of threads.
const CLAUDE_UNUSED_TOOLS: &str = "ListAgents,ReportFindings";
/// How many characters Claude spends on listing the user's skills in every new chat. By itself it
/// takes 1% of the model's window, about 10,000 tokens with a million. This still leaves more
/// than 140 skills a line each; a shorter list is not touched.
const SKILL_LIST_BUDGET: (&str, &str) = ("SLASH_COMMAND_TOOL_CHAR_BUDGET", "20000");

/// Sets `SKILL_LIST_BUDGET` unless the user chose a size in the environment or in `config_dir`.
fn limit_skill_list(cmd: &mut Command, instance_env: &[(String, String)], config_dir: Option<PathBuf>) {
    let (name, budget) = SKILL_LIST_BUDGET;
    let chosen = std::env::var_os(name).is_some()
        || instance_env.iter().any(|(key, _)| key == name)
        || config_dir.is_some_and(|dir| {
            std::fs::read_to_string(dir.join("settings.json")).is_ok_and(|settings| {
                settings.contains("\"skillListingBudgetFraction\"") || settings.contains(name)
            })
        });
    if !chosen {
        cmd.env(name, budget);
    }
}

/// The request that gives a running Claude its MCP servers. With `--mcp-config` instead, Claude
/// starts only after every MCP server of the user has connected or timed out.
const SET_MCP_SERVERS: &str = "mcp_set_servers";

/// Flags and requests a Claude binary rejected during this server run.
static CLAUDE_REJECTED_FLAGS: std::sync::Mutex<Vec<(PathBuf, &str)>> =
    std::sync::Mutex::new(Vec::new());

fn claude_rejects(bin_path: &Path, flag: &str) -> bool {
    CLAUDE_REJECTED_FLAGS
        .lock()
        .map(|known| known.iter().any(|(bin, rejected)| bin == bin_path && *rejected == flag))
        .unwrap_or(false)
}

/// Remembers the flag that `stderr` says this binary does not know. Returns whether that is
/// news, so that starting again without the flag can help.
fn remember_claude_rejected_flag(bin_path: &Path, stderr: &str) -> bool {
    let Some(flag) = unknown_claude_flag(stderr) else {
        return false;
    };
    remember_claude_rejects(bin_path, flag)
}

/// Returns whether that is news.
fn remember_claude_rejects(bin_path: &Path, flag: &'static str) -> bool {
    if claude_rejects(bin_path, flag) {
        return false;
    }
    CLAUDE_REJECTED_FLAGS
        .lock()
        .map(|mut known| known.push((bin_path.to_path_buf(), flag)))
        .is_ok()
}

/// Commander reports an unrecognized flag as `error: unknown option '--thinking-display'`.
fn unknown_claude_flag(stderr: &str) -> Option<&'static str> {
    let lower = stderr.to_ascii_lowercase();
    if !lower.contains("unknown option") && !lower.contains("unrecognized") {
        return None;
    }
    [THINKING_DISPLAY_FLAG, SUBAGENT_TEXT_FLAG, STABLE_PROMPT_FLAG]
        .into_iter()
        .find(|flag| lower.contains(flag))
}

#[allow(clippy::too_many_arguments)]
fn build_provider_command(
    bin_path: &Path,
    provider: &str,
    instance_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
    context_window: Option<u64>,
    claude: &claude_live::ClaudeOptions,
    runtime_mode: &str,
    interaction_mode: &str,
    resume_id: Option<&str>,
    prompt: &str,
    image_attachments: &[(PathBuf, String)],
    all_attachment_paths: &[PathBuf],
    attachments_dir: &Path,
    additional_directories: &[String],
    settings: &Value,
    config: &crate::config::ServerConfig,
    cwd: Option<&str>,
    fast_tools_mcp: Option<&FastToolsMcpTurnConfig>,
) -> (Command, Option<String>) {
    let mut cmd = crate::provider_runtime::build_spawn_command(bin_path);

    cmd.env_remove("CLAUDECODE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    // Apply per-instance environment overrides from settings (excluding redacted placeholders).
    let instance_env = crate::provider_accounts::environment(config, settings, instance_id);
    for (name, value) in &instance_env {
        cmd.env(name, value);
    }

    if provider == "claudeAgent" {
        let config_dir = instance_env
            .iter()
            .find(|(name, _)| name == "CLAUDE_CONFIG_DIR")
            .map(|(_, dir)| PathBuf::from(dir))
            .or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))
            .or_else(|| Some(config.home_dir.join(".claude")));
        limit_skill_list(&mut cmd, &instance_env, config_dir);
    }

    // Native slash commands must start the payload; anything else gets its inline
    // `@alias(task)` directives spelled out for the Agent tool.
    let effective_prompt = if provider == "claudeAgent"
        && crate::harness_policy::is_native_slash_command(prompt)
    {
        prompt.trim().to_string()
    } else if provider == "claudeAgent" {
        let base = crate::harness_policy::claude_subagent_prompt(prompt);
        if effort == Some("ultrathink") {
            format!("ultrathink\n\n{base}")
        } else {
            base
        }
    } else if provider == "antigravity" && interaction_mode == "plan" {
        format!(
            "You are in plan mode. Do not modify files or run mutating commands; inspect the workspace and present a clear step-by-step plan.\n\n{prompt}"
        )
    } else {
        prompt.to_string()
    };

    let mut stdin_payload: Option<String> = None;

    match provider {
        "claudeAgent" => {
            let config_dir =
                crate::provider_accounts::claude_config_dir(config, settings, instance_id);
            let enable_artifacts = settings
                .pointer("/providers/claudeAgent/enableArtifacts")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            crate::provider_runtime::apply_claude_process_env(
                &mut cmd,
                &config.home_dir,
                config_dir.as_deref(),
                &instance_env,
                enable_artifacts,
            );
            cmd.stdin(Stdio::piped());
            stdin_payload = Some(build_claude_stream_json_user_line(
                &effective_prompt,
                image_attachments,
            ));
            cmd.args([
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
            ]);
            if !all_attachment_paths.is_empty() && attachments_dir.is_dir() {
                cmd.args(["--add-dir", &attachments_dir.to_string_lossy()]);
            }
            for dir in additional_directories {
                cmd.args(["--add-dir", dir]);
            }
            if let Some(sid) = resume_id {
                cmd.args(["--resume", sid]);
            }
            // Saint's host policy and subagents, as the TypeScript adapter gave the SDK session.
            // Passed as files: a multi-line argument does not survive a `.cmd` shim on Windows.
            let capabilities = crate::harness_policy::HarnessCapabilities::for_provider(
                provider,
                fast_tools_mcp.is_some(),
                fast_tools_mcp.is_some_and(|mcp| mcp.writable),
                fast_tools_mcp.is_some_and(|mcp| mcp.browser),
            );
            let mut policy = crate::harness_policy::claude_system_prompt_append(
                crate::harness_policy::HarnessCapabilities {
                    shell: fast_tools_mcp.is_some_and(|mcp| mcp.shell),
                    outside_files: fast_tools_mcp.is_some_and(|mcp| !mcp.rules.files),
                    reply: fast_tools_mcp.is_some_and(|mcp| !mcp.rules.stop),
                    ..capabilities
                },
            );
            // A process of a turn with other tools does not fit, because this file differs.
            if fast_tools_mcp.is_some_and(|mcp| mcp.computer) {
                policy.push('\n');
                policy.push_str(crate::agent_gateway::computer_guidance::INSTRUCTIONS);
            }
            if let Some(lesson) = crate::learning::instructions(&config.chat_workspace_root, cwd) {
                policy.push_str("\n\n");
                policy.push_str(&lesson);
            }
            if let Some(path) = crate::harness_policy::content_file("txt", &policy) {
                cmd.arg("--append-system-prompt-file").arg(path);
            }
            if let Some(path) = crate::harness_policy::content_file(
                "json",
                &crate::harness_policy::claude_subagents().to_string(),
            ) {
                cmd.arg("--agents").arg(path);
            }
            if let Some(m) = &claude.model {
                cmd.args(["--model", m]);
            }
            // Every other level is a setting, because a live process can change those.
            if claude.max_effort {
                cmd.args(["--effort", "max"]);
            }
            // Claude Code omits thinking text in print mode unless a display is requested.
            if claude.thinking != Some(false) && !claude_rejects(bin_path, THINKING_DISPLAY_FLAG) {
                cmd.args([THINKING_DISPLAY_FLAG, "summarized"]);
            }
            if !claude_rejects(bin_path, SUBAGENT_TEXT_FLAG) {
                cmd.arg(SUBAGENT_TEXT_FLAG);
            }
            if !claude_rejects(bin_path, STABLE_PROMPT_FLAG) {
                cmd.arg(STABLE_PROMPT_FLAG);
            }
            cmd.args(["--disallowedTools", CLAUDE_UNUSED_TOOLS]);
            cmd.args(["--settings", &claude.spawn_settings().to_string()]);
            if claude.permission_mode == "bypassPermissions" {
                cmd.arg("--dangerously-skip-permissions");
            } else {
                cmd.args(["--permission-mode", claude.permission_mode]);
                if runtime_mode == "full-access" {
                    // A full-access thread in plan mode returns to full access in this process.
                    cmd.arg("--allow-dangerously-skip-permissions");
                }
            }
            // Claude asks this process, over its stream, before it does what needs permission.
            cmd.args(["--permission-prompt-tool", "stdio"]);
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
            cmd.stdin(Stdio::null())
                .env("NO_BROWSER", "true")
                .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
            if let Some(cid) = resume_id {
                cmd.args(["--conversation", cid]);
            } else {
                cmd.arg("--new-project");
            }
            cmd.args(["--dangerously-skip-permissions", "--print-timeout", "0s"]);
            if let Some(m) = model.filter(|m| !m.is_empty() && *m != "default" && *m != "auto") {
                let cli_model = resolve_antigravity_cli_model_label(m, effort);
                cmd.args(["--model", &cli_model]);
            }
            cmd.args(["--output-format", "stream-json", "-p", &effective_prompt]);
        }
        "codex" => {
            cmd.stdin(Stdio::piped());
            let codex_prompt =
                if effective_prompt.trim().is_empty() && !image_attachments.is_empty() {
                    "Please inspect the attached image(s).".to_string()
                } else {
                    effective_prompt
                };
            stdin_payload = Some(codex_prompt);
            for dir in additional_directories {
                cmd.args(["--add-dir", dir]);
            }
            cmd.arg("exec");
            if let Some(sid) = resume_id {
                cmd.args(["resume", sid]);
            }
            cmd.args(["--json", "--skip-git-repo-check"]);
            if let Some(m) = model.filter(|m| !m.is_empty() && *m != "default" && *m != "auto") {
                cmd.args(["--model", m]);
            }
            if let Some(window) = context_window {
                cmd.args(["-c", &format!("model_context_window={window}")]);
            }
            if let Some(eff) = effort.filter(|e| !e.is_empty() && *e != "auto") {
                cmd.args(["-c", &format!("model_reasoning_effort={eff}")]);
            }
            if let Some(mcp) = fast_tools_mcp {
                cmd.env(
                    super::server_and_provider::mcp::CODEX_GATEWAY_TOKEN_ENV,
                    &mcp.token,
                );
                super::server_and_provider::mcp::configure_codex(
                    &mut cmd,
                    &mcp.url,
                    &mcp.connectors,
                );
                let codex_home =
                    crate::provider_accounts::codex_home(config, settings, instance_id)
                        .ok()
                        .flatten()
                        .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
                        .unwrap_or_else(|| config.home_dir.join(".codex"));
                super::server_and_provider::mcp::exclude_gateway_token_from_codex_shells(
                    &mut cmd,
                    &codex_home,
                );
            }
            if runtime_mode == "full-access" {
                cmd.arg("--dangerously-bypass-approvals-and-sandbox");
            } else if runtime_mode == "auto" {
                cmd.arg("--full-auto");
            }
            for (img, _) in image_attachments {
                cmd.args(["--image", &img.to_string_lossy()]);
            }
            cmd.arg("-");
        }
        "opencode" => {
            cmd.stdin(Stdio::null());
            cmd.arg("run");
            if let Some(m) = model.filter(|m| !m.is_empty() && *m != "default" && *m != "auto") {
                cmd.args(["--model", m]);
            }
            if let Some(v) = effort.filter(|e| !e.is_empty() && *e != "auto") {
                cmd.args(["--variant", v]);
            }
            for p in all_attachment_paths {
                cmd.args(["-f", &p.to_string_lossy()]);
            }
            cmd.arg(&effective_prompt);
        }
        _ => {
            cmd.stdin(Stdio::null());
            if let Some(m) = model.filter(|m| !m.is_empty() && *m != "default" && *m != "auto") {
                cmd.args(["--model", m]);
            }
            cmd.arg(&effective_prompt);
        }
    }

    (cmd, stdin_payload)
}

/// Saves and publishes the next piece of an assistant message.
fn emit_delta(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    msg_id: &str,
    created_at: &str,
    delta: &str,
    full_so_far: &str,
) {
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
}

async fn run_live_provider_turn(mut req: LiveTurnRequest) {
    let _occupied = OccupiedThread::hold(&req);
    let computer = &req.state.computer;
    let computer = computer.begin_turn(&req.state, &req.thread_id, &req.turn_id);
    let checkout = crate::thread_git_metadata::TurnCheckout::hold(
        &req.state,
        &req.thread_id,
        &req.turn_id,
        req.cwd.as_deref(),
    );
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
        .map(ToString::to_string)
        .and_then(|effort| {
            if effort != "auto" {
                return Some(effort);
            }
            let (message, previous_failed) = effort_inputs(&req);
            let text = message.as_deref().unwrap_or(&req.prompt);
            let model = model.as_deref().unwrap_or_default();
            effort_router::route(&provider, model, text, previous_failed).map(str::to_string)
        });
    let effort = Some(req.prompt.as_str())
        .filter(|prompt| effort_router::is_deep(prompt))
        .and_then(|_| {
            let model = model.as_deref().unwrap_or_default();
            effort_router::deepest(&provider, model, effort.as_deref())
        })
        .map(str::to_string)
        .or(effort);
    let context_window = req
        .model_selection
        .pointer("/options/contextWindow")
        .and_then(Value::as_str)
        .and_then(|selected| {
            let model = model.as_deref().unwrap_or_default();
            crate::agent_gateway::codex_context_window(model, selected)
        });
    req.prompt = goals::with_goal(&req.state, &req.thread_id, req.prompt);

    let Some((bin_path, _default_bin)) =
        resolve_configured_binary(&req.state, &provider, &instance_id)
    else {
        let err_msg =
            format!("Provider CLI for '{provider}' is not installed or not found on PATH.");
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
        emit_turn_completed_activity(
            &req.state,
            &req.thread_id,
            &req.turn_id,
            &provider,
            "error",
            None,
            Some(&err_msg),
        );
        start_next_turn(&req, false).await;
        return;
    };

    let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel::<LiveMessage>();
    req.state
        .turn_runtime
        .register_active_turn(
            &req.state,
            &req.thread_id,
            &req.turn_id,
            cancel_tx,
            if matches!(provider.as_str(), "codex" | "claudeAgent") {
                Some(steer_tx)
            } else {
                None
            },
        )
        .await;
    // These end or replace the conversation a message would join.
    let command = req.prompt.split_whitespace().next();
    if !matches!(command, Some("/compact" | "/clear")) {
        let settings = (
            req.model_selection.clone(),
            req.runtime_mode.clone(),
            req.interaction_mode.clone(),
        );
        let runtime = &req.state.turn_runtime;
        runtime.let_waiting_join(&req.state, &req.thread_id, &req.turn_id, settings).await;
    }
    let mut tasks_rx = tokio::sync::mpsc::unbounded_channel().1;
    if matches!(provider.as_str(), "codex" | "claudeAgent" | "opencode") {
        let runtime = &req.state.turn_runtime;
        tasks_rx = runtime.accept_tasks(&req.thread_id, &req.turn_id).await;
    }
    // Git needs a second or so for this in a large repository. Claude starts meanwhile; it gets
    // the prompt, and with it the chance to change files, only once the picture is taken.
    let mut turn_start = Some(record_turn_start(&req));
    if provider != "claudeAgent" {
        picture_taken(&mut turn_start).await;
    }
    let hub_baseline =
        crate::hub_outputs::Baseline::take(&req.state, &req.thread_id, &req.turn_id).await;
    if provider != "claudeAgent" {
        emit_turn_started_activity(
            &req.state,
            &req.thread_id,
            &req.turn_id,
            &provider,
            model.as_deref(),
        );
    }

    let settings = load_settings(&req.state);
    let mut current_resume_id = load_persisted_resume_id(&req.state, &req.thread_id, &provider);
    let carried = unanswered::carry_over(&mut req, &provider, current_resume_id.as_deref());
    stopped_calls::tell(&mut req, &provider);
    if current_resume_id.is_none() {
        history::bring_along(&mut req, &carried);
    }
    let (mut claude_tasks, mut claude_cache) = if provider == "claudeAgent" {
        load_claude_state(&req.state, &req.thread_id)
    } else {
        Default::default()
    };
    let claude_options = claude_live::ClaudeOptions::new(
        model.as_deref(),
        effort.as_deref(),
        req.model_selection.get("options").and_then(Value::as_object),
        &req.runtime_mode,
        &req.interaction_mode,
    );
    let claude_processes = req.state.claude_processes.clone();
    let mut claude_generation = claude_processes.generation(&req.thread_id);
    let mut claude_agents = claude_processes.agents(&req.thread_id);
    // The process the thread's previous turn left running.
    let woken = req.woken.is_some();
    let mut idle_claude = if let Some(process) = req.woken.take() {
        Some(*process)
    } else if provider == "claudeAgent" {
        claude_processes.claim(&req.thread_id).await
    } else {
        // Its background tasks would report into another provider's conversation.
        claude_processes.stop_idle(&req.thread_id);
        None
    };
    let waits_for_tasks = req.waits_for_tasks || goals::is_pursued(&req.state, &req.thread_id);
    // A copy of the conversation would leave the tasks of this process behind.
    let claude_works_on = woken
        || idle_claude
            .as_ref()
            .is_some_and(|process| !process.session.background_tasks.is_empty());
    let background_compaction =
        provider == "claudeAgent" && crate::background_compaction::enabled(&req.state);
    let ordinary_prompt = !req.prompt.trim_start().starts_with('/');
    // The compacted copy this turn continues instead, with what to go back to if Claude does
    // not take it.
    let mut claude_copy: Option<ClaudeCopySwap> = None;
    if let Some(ready) = claude_processes.compactions.take(&req.thread_id) {
        if background_compaction && ordinary_prompt && !claude_works_on {
            let session = current_resume_id.as_deref();
            if let Some(copy) = ready.replaces(session, &req.model_selection).await {
                let original = current_resume_id.replace(copy.copy_id.clone());
                claude_copy = Some(ClaudeCopySwap {
                    original,
                    taken: false,
                    cache: claude_cache.take(),
                    agents: std::mem::take(&mut claude_agents),
                    copy,
                });
            }
        }
    }
    let mut claude_launched: Option<claude_compaction::Launch> = None;
    let mut claude_last_assistant: Option<String> = None;
    let mut claude_compacted = false;
    // Tokens used and the window Claude compacts at, when it does that by itself.
    let mut claude_window: Option<(f64, f64)> = None;
    // This turn's process, once the turn is over and it can serve the next one.
    let mut settled_claude: Option<claude_live::ClaudeProcess> = None;
    // The token and cost fields of the `turn.completed` row, when the provider reports them.
    let mut turn_accounting: Option<Value> = None;
    let mut claude_announced = false;
    // A fast-mode state a result reported; TypeScript publishes it after `turn.completed`.
    let mut claude_fast_mode: Option<Value> = None;
    let mut retried = false;

    let mut assistant_msg_id = format!("msg-{}", Uuid::new_v4());
    let mut assistant_created_at = now_iso();
    let mut claude_cut_off = false;
    // The user messages written to Claude's stdin (the prompt and each steer) without a
    // `result`, and whether any has one. Reset at the start of every attempt.
    let mut claude_unanswered: claude_live::Unanswered;
    let mut claude_answered: bool;
    let mut claude_sealed_output: bool;
    let mut accumulated_text = String::new();
    let mut final_result_text: Option<String>;
    let mut stream_error: Option<String>;
    let mut interrupted = false;
    let mut emitted_streaming_delta;
    let mut reasoning =
        crate::provider_runtime::ReasoningTracker::new(&req.thread_id, &req.turn_id);
    let mut claude_thinking_streamed = false;
    let mut observed_resume_id: Option<String>;
    let mut exit_status: std::io::Result<std::process::ExitStatus> =
        Err(std::io::Error::other("provider turn did not run"));
    let mut stderr_text = String::new();
    // Provider-native subagents (Codex collab conversations, Claude Task/Agent calls) get
    // child threads; their transcripts stream there, not into this turn's messages.
    let mut subagents =
        native_subagents::NativeSubagentMaterializer::new(&req.thread_id, &req.turn_id);
    let mut child_streams = native_subagents::ChildConversationStreams::new(&req.turn_id);
    let mut claude_calls = crate::tool_rows::ClaudeCalls::default();
    let mut claude_notices = crate::claude_notices::ClaudeNotices::default();
    let mut monitor_events = crate::claude_monitor::MonitorEvents::since(chrono::Utc::now());
    let mut claude_task_requests = turn_tasks::ClaudeTasks::default();
    // The saved Claude login no longer works, whatever the CLI calls it.
    let mut login_expired = false;
    let mut login_retried = false;
    // What Claude wrote while Saint waited for the answer to a request.
    let mut skipped_lines = std::collections::VecDeque::new();

    loop {
        accumulated_text.clear();
        final_result_text = None;
        stream_error = None;
        observed_resume_id = None;
        emitted_streaming_delta = false;
        claude_unanswered = Default::default();
        // Nobody asked for what a woken process says.
        claude_answered = woken;
        claude_sealed_output = false;

        // TypeScript `agentGatewayCapabilitiesFor`: only a full-access session may let
        // Saint-owned tools write workspace files.
        let writable = req.runtime_mode == "full-access" && req.interaction_mode != "plan";
        let external_opencode = provider == "opencode"
            && opencode::Account::external(&settings, &instance_id).is_some();
        let mut fast_tools_mcp = prepare_fast_tools_mcp_config(
            &provider,
            &req.state,
            writable,
            req.cwd.as_deref(),
            Some(crate::agent_gateway::GatewayCaller {
                thread_id: req.thread_id.clone(),
                turn_id: Some(req.turn_id.clone()),
                workspace_write: writable,
                background_turn: None,
            }),
            claude_rejects(&bin_path, SET_MCP_SERVERS),
        )
        // Other clients of the account's own OpenCode server would share the credential.
        .filter(|_| !external_opencode);
        // Claude gets the host policy as its system prompt. Every other provider gets it once,
        // at the start of its provider session (TypeScript `takeSaintHarnessPolicyForSession`);
        // a native slash command must still start the payload.
        let slash_command = crate::harness_policy::is_native_slash_command(&req.prompt);
        let takes_context = provider != "claudeAgent" && !slash_command;
        // A summary keeps the work, not Saint's rules, so the next turn says them again.
        let forgot = takes_context
            && req.state.db.as_ref().is_some_and(|db| {
                let db = db.lock().ok();
                db.is_some_and(|db| db.compacted_since_last_turn(&req.thread_id, &req.turn_id).unwrap_or(false))
            });
        let browser = crate::agent_gateway::browser_tools::available(&req.state, &req.thread_id);
        let context_with = |gateway: bool| {
            let mut parts = Vec::new();
            if takes_context && (forgot || current_resume_id.is_none()) {
                let capabilities = crate::harness_policy::HarnessCapabilities::for_provider(
                    &provider, gateway, writable, browser,
                );
                let policy = if provider == "codex" {
                    crate::harness_policy::codex_harness_instructions(capabilities)
                } else {
                    crate::harness_policy::render_saint_harness_policy(capabilities)
                };
                parts.push(policy);
                parts.extend(crate::learning::instructions(
                    &req.state.config.chat_workspace_root,
                    req.cwd.as_deref(),
                ));
            }
            if takes_context && gateway && computer {
                parts.push(crate::agent_gateway::computer_guidance::INSTRUCTIONS.to_string());
            }
            if parts.is_empty() {
                return String::new();
            }
            let context = crate::harness_policy::saint_host_context(&parts.join("\n\n"));
            format!("{context}\n\n")
        };
        let mut host_context = context_with(fast_tools_mcp.is_some());
        // 1. Antigravity speaks ACP and OpenCode has a server. A CLI that does not runs once in
        //    print mode, where nothing can be asked.
        if matches!(provider.as_str(), "antigravity" | "opencode") {
            let mut segment = crate::provider_runtime::AssistantSegment::new(
                &assistant_msg_id,
                &assistant_created_at,
            );
            let output = acp::Output {
                text: &mut accumulated_text,
                resume_id: &mut observed_resume_id,
                reasoning: &mut reasoning,
                segment: &mut segment,
                emit_delta: &emit_delta,
            };
            let plan_mode = req.interaction_mode == "plan";
            let gateway = fast_tools_mcp.as_ref();
            let connectors = gateway.map(|mcp| mcp.connectors.as_slice());
            let connectors = connectors.unwrap_or_default();
            let gateway = gateway.map(|mcp| (mcp.url.as_str(), mcp.token.as_str()));
            let outcome = if provider == "opencode" {
                let account = opencode::Account::for_model(
                    &req.state.config,
                    &settings,
                    &instance_id,
                    bin_path.clone(),
                    model.as_deref(),
                );
                let mut account = match account {
                    Ok(account) => account,
                    Err(message) => {
                        stream_error = Some(message);
                        break;
                    }
                };
                let option = |name: &str| req.model_selection["options"][name].as_str();
                if let (Some(model), Some(window)) = (model.as_deref(), option("contextWindow")) {
                    let cwd = Path::new(req.cwd.as_deref().unwrap_or("/"));
                    account.limit_window(&req.state, &instance_id, cwd, model, window).await;
                }
                let turn = opencode::OpenCodeTurn {
                    state: &req.state,
                    account,
                    thread_id: &req.thread_id,
                    turn_id: &req.turn_id,
                    cwd: req.cwd.as_deref(),
                    model: model.as_deref(),
                    variant: option("variant").or(effort.as_deref()),
                    agent: option("agent"),
                    runtime_mode: &req.runtime_mode,
                    plan_mode,
                    resume_id: current_resume_id.as_deref(),
                    preamble: &host_context,
                    prompt: &req.prompt,
                    aside: req.aside.as_deref(),
                    images: &req.image_attachments,
                    gateway,
                    connectors,
                };
                let (outcome, cost) = opencode::run_turn(&turn, &mut cancel_rx, &mut tasks_rx, output).await;
                // The plain CLI, which may take over, stops nothing.
                tasks_rx.close();
                turn_accounting = cost.map(|cost| json!({ "totalCostUsd": cost }));
                outcome
            } else {
                let turn = acp::AcpTurn {
                    state: &req.state,
                    binary: &bin_path,
                    environment: crate::provider_accounts::environment(
                        &req.state.config,
                        &settings,
                        &instance_id,
                    ),
                    thread_id: &req.thread_id,
                    turn_id: &req.turn_id,
                    cwd: req.cwd.as_deref(),
                    additional_directories: &req.additional_directories,
                    model: model.as_deref(),
                    effort: effort.as_deref(),
                    runtime_mode: &req.runtime_mode,
                    plan_mode,
                    resume_id: current_resume_id.as_deref(),
                    preamble: &host_context,
                    prompt: &req.prompt,
                    aside: req.aside.as_deref(),
                    images: &req.image_attachments,
                    has_attachments: !req.all_attachment_paths.is_empty(),
                    gateway,
                    connectors,
                };
                acp::run_turn(&turn, &mut cancel_rx, output).await
            };
            assistant_msg_id = segment.msg_id.clone();
            assistant_created_at = segment.created_at.clone();
            claude_sealed_output |= segment.sealed_any;
            match outcome {
                acp::Outcome::Completed => {
                    exit_status = Ok(std::process::ExitStatus::default());
                    break;
                }
                acp::Outcome::Interrupted => {
                    interrupted = true;
                    break;
                }
                acp::Outcome::Failed(error) => {
                    stream_error = Some(error);
                    break;
                }
                acp::Outcome::Unavailable(reason) => {
                    if plan_mode
                        || req.runtime_mode != "full-access"
                        || !req.additional_directories.is_empty()
                    {
                        stream_error = Some(if reason.is_empty() {
                            format!("{provider} does not support the Agent Client Protocol.")
                        } else {
                            reason
                        });
                        break;
                    }
                    tracing::warn!(provider = %provider, %reason, "No live session; this turn runs in CLI mode without Saint's tools");
                    // Run once, the CLI has no way to reach Saint's tools.
                    fast_tools_mcp = None;
                    host_context = context_with(false);
                }
            }
        }
        let prompt = format!("{host_context}{}", req.prompt);

        // 2. Codex `app-server` JSON-RPC path (live steer, interactive approvals, native localImage).
        //    Falls back cleanly to `codex exec --json` if `app-server` cannot start/initialize.
        if provider == "codex" {
            let config = &req.state.config;
            let codex_home = crate::provider_accounts::codex_home(config, &settings, &instance_id);
            let codex_home = match codex_home {
                Ok(home) => home,
                Err(error) => {
                    stream_error = Some(error);
                    break;
                }
            };
            let codex_params = crate::provider_runtime::CodexAppServerTurnParams {
                additional_directories: &req.additional_directories,
                state: &req.state,
                bin_path: &bin_path,
                thread_id: &req.thread_id,
                turn_id: &req.turn_id,
                cwd: req.cwd.as_deref(),
                codex_home,
                environment: crate::provider_accounts::environment(config, &settings, &instance_id),
                fast_mode: req
                    .model_selection
                    .pointer("/options/fastMode")
                    .and_then(Value::as_bool),
                model: model.as_deref(),
                effort: effort.as_deref(),
                context_window,
                runtime_mode: &req.runtime_mode,
                plan_mode: req.interaction_mode == "plan",
                resume_id: current_resume_id.as_deref(),
                prompt: &prompt,
                image_attachments: &req.image_attachments,
                fast_tools_mcp_url: fast_tools_mcp.as_ref().map(|m| m.url.as_str()),
                fast_tools_mcp_token: fast_tools_mcp.as_ref().map(|m| m.token.as_str()),
                connectors: fast_tools_mcp
                    .as_ref()
                    .map(|m| m.connectors.as_slice())
                    .unwrap_or_default(),
            };
            let mut segment = crate::provider_runtime::AssistantSegment::new(
                &assistant_msg_id,
                &assistant_created_at,
            );
            let codex_outcome = crate::provider_runtime::run_codex_app_server_turn(
                &codex_params,
                &mut cancel_rx,
                &mut steer_rx,
                &mut tasks_rx,
                &mut accumulated_text,
                &mut observed_resume_id,
                &mut reasoning,
                &mut segment,
                &mut subagents,
                &mut child_streams,
                &emit_delta,
                &emit_activity,
                &emit_reasoning_activity,
                &seal_segment_message,
            )
            .await;
            assistant_msg_id = segment.msg_id.clone();
            assistant_created_at = segment.created_at.clone();
            claude_sealed_output |= segment.sealed_any;
            match codex_outcome {
                crate::provider_runtime::CodexTurnOutcome::Completed => {
                    exit_status = Ok(std::process::ExitStatus::default());
                    break;
                }
                crate::provider_runtime::CodexTurnOutcome::Interrupted => {
                    interrupted = true;
                    break;
                }
                crate::provider_runtime::CodexTurnOutcome::Failed(err_msg) => {
                    stream_error = Some(err_msg);
                    break;
                }
                // `codex exec` has no plan mode, so it would carry the plan out.
                crate::provider_runtime::CodexTurnOutcome::FallbackToExec(reason)
                    if req.interaction_mode == "plan" =>
                {
                    stream_error = Some(format!(
                        "Codex plan mode needs `codex app-server`, which did not start: {reason}"
                    ));
                    break;
                }
                crate::provider_runtime::CodexTurnOutcome::FallbackToExec(reason) => {
                    tracing::debug!(%reason, "codex app-server unavailable; falling back to codex exec");
                }
            }
        }

        let (mut cmd, mut stdin_payload) = build_provider_command(
            &bin_path,
            &provider,
            &instance_id,
            model.as_deref(),
            effort.as_deref(),
            context_window,
            &claude_options,
            &req.runtime_mode,
            &req.interaction_mode,
            current_resume_id.as_deref(),
            &prompt,
            &req.image_attachments,
            &req.all_attachment_paths,
            &req.state.config.attachments_dir,
            &req.additional_directories,
            &settings,
            &req.state.config,
            req.cwd.as_deref(),
            fast_tools_mcp.as_ref(),
        );
        let opens_chat = provider == "claudeAgent"
            && current_resume_id.is_none()
            && fast_tools_mcp.as_ref().is_some_and(|mcp| !mcp.rules.files)
            && !crate::harness_policy::is_native_slash_command(&prompt);
        if let Some(payload) = stdin_payload.as_mut().filter(|_| opens_chat) {
            workspace_brief::add(payload, req.cwd.as_deref()).await;
        }
        // The gateway token reaches each provider only through its own MCP config (Claude
        // headers, Codex's excluded variable): an inherited variable would let the model's shell
        // commands read it.
        if let Some(ref cwd) = req.cwd {
            if Path::new(cwd).is_dir() {
                cmd.current_dir(cwd);
            }
        }
        // Inject active GitLab auth & loopback shim env so provider tool calls can authenticate seamlessly.
        for (k, v) in req.state.gitlab_auth.child_env_for_scope(None).await {
            cmd.env(k, v);
        }

        if provider == "opencode" {
            match crate::self_hosted_models::turn_env(&settings, &instance_id, model.as_deref()) {
                Ok(env) => {
                    cmd.envs(env);
                }
                Err(message) => {
                    stream_error = Some(message);
                    break;
                }
            }
        }

        // Everything a Claude process is given for good, to tell whether a live one still fits.
        let claude_launch = (provider == "claudeAgent").then(|| {
            let attachments_dir = &req.state.config.attachments_dir;
            let fixed = json!({
                "runtimeMode": req.runtime_mode,
                "instanceId": instance_id,
                "gateway": fast_tools_mcp.is_some(),
                "launchArgs": settings.pointer("/providers/claudeAgent/launchArgs"),
            });
            let equipment = claude_live::ClaudeEquipment {
                thinking_display: claude_options.thinking != Some(false)
                    && !claude_rejects(&bin_path, THINKING_DISPLAY_FLAG),
                attachments: !req.all_attachment_paths.is_empty() && attachments_dir.is_dir(),
                writable,
                connectors: fast_tools_mcp
                    .as_ref()
                    .map(|mcp| mcp.connectors.clone())
                    .unwrap_or_default(),
            };
            let fingerprint =
                claude_live::launch_fingerprint(&cmd, &claude_options, attachments_dir, &fixed);
            if background_compaction {
                claude_launched =
                    claude_compaction::Launch::of(&cmd, &req.state.config.home_dir);
            }
            (fingerprint, equipment)
        });
        let mut live_claude: Option<(claude_live::ClaudeProcess, bool)> = None;
        if let (Some((fingerprint, equipment)), Some(mut process)) =
            (&claude_launch, idle_claude.take())
        {
            let fits = process.session.session_id == current_resume_id
                && process.accepts(fingerprint, equipment, claude_generation);
            let applied = if woken {
                Some(false)
            } else if fits {
                process.apply_options(&claude_options).await
            } else {
                None
            };
            match applied {
                Some(model_changed) => {
                    if let (Some(live), Some(turn)) = (&process.session.mcp, &fast_tools_mcp) {
                        live.resume_for(turn);
                    }
                    if let Some(left) = process.background.take() {
                        let left = *left;
                        subagents = left.subagents;
                        child_streams = left.children;
                        subagents.next_turn(&req.turn_id);
                        child_streams.next_turn(&req.turn_id);
                        claude_notices = left.notices;
                        claude_calls = left.calls;
                        claude_agents = left.agents;
                        claude_task_requests = left.requests;
                        monitor_events = left.monitor_events;
                        skipped_lines = left.skipped;
                    }
                    live_claude = Some((process, model_changed));
                }
                // The new process resumes the same conversation, so this one has to be gone.
                None => process.shutdown().await,
            }
        }

        let reused_claude = live_claude.is_some();
        let mut claude_live_stdin: Option<tokio::process::ChildStdin> = None;
        let mut claude_session: Option<claude_live::ClaudeSession> = None;
        let mut claude_start = ClaudeStart::New;
        let (mut child, tree, mut stdout_lines, stderr, stderr_task);
        if let Some((process, model_changed)) = live_claude {
            claude_start = ClaudeStart::Live { model_changed };
            claude_live_stdin = Some(process.stdin);
            claude_session = Some(process.session);
            child = process.child;
            tree = process.tree;
            stdout_lines = Some(process.lines);
            stderr = process.stderr;
            stderr_task = process.stderr_task;
        } else {
            // Stop the whole tree (npm shim -> node) with the child, not just the shim.
            (child, tree) = match crate::provider_runtime::spawn_agent(&req.state, &mut cmd) {
                Ok(spawned) => spawned,
                Err(err) => {
                    req.state
                        .turn_runtime
                        .finish_active_turn(&req.state, &req.thread_id, &req.turn_id)
                        .await;
                    req.state
                        .active_turn_cancels
                        .lock()
                        .await
                        .remove(&req.thread_id);
                    let err_msg = format!("Failed to start {provider} ({}): {err}", bin_path.display());
                    emit_activity(
                        &req.state,
                        &req.thread_id,
                        &req.turn_id,
                        "error",
                        "runtime.error",
                        &err_msg,
                        json!({ "provider": provider }),
                    );
                    if let Some(db) = req.state.db.as_ref().and_then(|db| db.lock().ok()) {
                        crate::runtime_journal::record_turn_completed(
                            &db,
                            &req.thread_id,
                            &req.turn_id,
                            &now_iso(),
                            &turn_completed_activity(&provider, "error", None, Some(&err_msg)).2,
                        );
                    }
                    emit_turn_completed_activity(
                        &req.state,
                        &req.thread_id,
                        &req.turn_id,
                        &provider,
                        "error",
                        None,
                        Some(&err_msg),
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
            req.state.economy.own(child.id(), &req.thread_id);

            // Read stderr concurrently so pipe buffers never deadlock.
            (stderr, stderr_task) = claude_live::StderrTail::collect(child.stderr.take());
            stdout_lines = child.stdout.take().map(|out| BufReader::new(out).lines());
            if let Some((fingerprint, equipment)) = claude_launch {
                claude_session = Some(claude_live::ClaudeSession {
                    fingerprint,
                    equipment,
                    options: claude_options.clone(),
                    usage: claude_live::ClaudeUsage::new(current_resume_id.is_some()),
                    context_window: None,
                    fast_mode: None,
                    background_tasks: Vec::new(),
                    precompute_off: false,
                    allow_all: false,
                    mcp: fast_tools_mcp.take(),
                    generation: claude_generation,
                    cwd: req.cwd.as_ref().map(PathBuf::from),
                    session_id: None,
                });
            }
        }

        // Ahead of the first message, so that its answer has Saint's tools.
        let mut claude_registered = false;
        if let Some(servers) = claude_session
            .as_ref()
            .filter(|_| !reused_claude)
            .and_then(|session| session.mcp.as_ref())
            .filter(|mcp| mcp.temp_config_path.is_none())
            .and_then(|mcp| mcp.claude_servers.clone())
        {
            if let (Some(mut pipe), Some(lines)) = (child.stdin.take(), stdout_lines.as_mut()) {
                claude_registered = true;
                let _ = write_claude_line(&mut pipe, &claude_hooks::register_line(true)).await;
                let refused =
                    claude_live::refuses_mcp_servers(&mut pipe, lines, &mut skipped_lines, servers)
                        .await;
                claude_live_stdin = Some(pipe);
                if refused && remember_claude_rejects(&bin_path, SET_MCP_SERVERS) {
                    skipped_lines.clear();
                    tree.kill();
                    let _ = child.kill().await;
                    let _ = stderr_task.await;
                    continue;
                }
            }
        }

        if provider == "claudeAgent" && !claude_announced {
            claude_announced = true;
            announce_claude_turn(
                &req,
                &instance_id,
                model.as_deref(),
                claude_options.auto_compact_window,
                claude_start,
            );
        }
        if let Some(payload_str) = stdin_payload.filter(|_| !woken) {
            use tokio::io::AsyncWriteExt;
            if provider == "claudeAgent" {
                // Claude's stream-json stdin stays open so mid-turn `steer` messages, and the
                // thread's next turns, reach the same process.
                let mut first = String::new();
                if claude_live_stdin.is_none() {
                    claude_live_stdin = child.stdin.take();
                }
                if !reused_claude && !claude_registered {
                    let mcp = claude_session.as_ref().and_then(|session| session.mcp.as_ref());
                    first = claude_hooks::register_line(mcp.is_some());
                }
                if let Some(stdin_pipe) = claude_live_stdin.as_mut() {
                    let _ = stdin_pipe.write_all(first.as_bytes()).await;
                    let _ = stdin_pipe.flush().await;
                }
                picture_taken(&mut turn_start).await;
                claude_unanswered.sent(&payload_str, None);
                if let Some(stdin_pipe) = claude_live_stdin.as_mut() {
                    let _ = stdin_pipe.write_all(payload_str.as_bytes()).await;
                    let _ = stdin_pipe.flush().await;
                }
            } else if let Some(mut stdin_pipe) = child.stdin.take() {
                tokio::spawn(async move {
                    let _ = stdin_pipe.write_all(payload_str.as_bytes()).await;
                    let _ = stdin_pipe.shutdown().await;
                });
            }
        }
        // Whether the turn left the process ready for another one.
        let mut claude_reusable = false;
        // A login or billing failure: the process keeps the credentials it started with.
        let mut claude_account_error = false;
        let mut claude_assistant_error: Option<String> = None;
        let mut claude_requests = claude_requests::ClaudeRequests::default();
        let mut claude_reply = batch_reply::BatchReply::default();
        // Claude says something nobody asked for: news of a background task.
        let mut claude_own_answer = false;
        // The turn is over once Claude has nothing left to say and nothing to ask.
        let mut claude_may_leave = woken;
        let mut workflow_tick = tokio::time::interval(std::time::Duration::from_secs(2));
        workflow_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Claude answered while background tasks still ran, and this turn waits for them. It
        // reports on them by itself, so its process ends with the turn.
        let mut claude_waited_for_tasks = false;
        // When Claude no longer has to wait for its background tasks.
        let mut background_deadline = tokio::time::Instant::now();
        let asker = claude_requests::Asker {
            state: &req.state,
            thread_id: &req.thread_id,
            turn_id: &req.turn_id,
            runtime_mode: &req.runtime_mode,
            saint_tools: crate::provider_requests::SaintTools::of(
                &req.state,
                &req.thread_id,
                &req.turn_id,
            ),
        };

        if let Some(lines) = stdout_lines.as_mut() {
            loop {
                let quiet = claude_may_leave
                    && claude_unanswered.is_empty()
                    && !claude_own_answer
                    && !claude_requests.is_open()
                    && skipped_lines.is_empty();
                if let Some(mut pipe) = claude_live_stdin.take_if(|_| quiet) {
                    steer_rx.close();
                    deliver_claude_steers(&mut steer_rx, &mut pipe, &mut claude_unanswered).await;
                    claude_live_stdin = Some(pipe);
                    if claude_unanswered.is_empty() {
                        tasks_rx.close();
                        while let Ok(request) = tasks_rx.try_recv() {
                            let call = |id: &str| claude_agents.current_call(id).to_string();
                            let launching = |id: &str| {
                                claude_calls
                                    .call(id)
                                    .or_else(|| child_streams.call(id))
                                    .is_some()
                            };
                            let frame = claude_task_requests.request(
                                request,
                                &claude_notices,
                                call,
                                launching,
                            );
                            send_task_request(
                                &mut claude_live_stdin,
                                &mut claude_task_requests,
                                frame,
                            )
                            .await;
                        }
                        claude_reusable = true;
                        break;
                    }
                }
                tokio::select! {
                    _ = &mut cancel_rx => {
                        interrupted = true;
                        // Before it is asked to stop: a command it leaves behind is lost then.
                        let members = tree.members();
                        if let (Some(mut pipe), Some(session)) =
                            (claude_live_stdin.take(), claude_session.as_mut())
                        {
                            // Claude can go on after an interrupt, and its background tasks with
                            // it, unless its conversation was dropped.
                            let keep = (!waits_for_tasks || session.background_tasks.is_empty())
                                && claude_processes.generation(&req.thread_id) == claude_generation;
                            let answering = !claude_unanswered.is_empty() || claude_own_answer;
                            if keep && answering {
                                if let Some(result) = claude_live::interrupt(
                                    &mut pipe,
                                    lines,
                                    &mut skipped_lines,
                                    &mut session.usage,
                                    claude_live::INTERRUPT_TIMEOUT,
                                )
                                .await
                                {
                                    session.usage.on_result(&result);
                                    claude_reusable = true;
                                }
                            } else if keep {
                                claude_reusable = true;
                            }
                            if claude_reusable {
                                for line in &skipped_lines {
                                    let line = serde_json::from_str(line).unwrap_or_default();
                                    session.hear_tasks(&line);
                                    // Read just before the interrupt, so it must not run again.
                                    note_claude_reads(&req, &mut claude_unanswered, &line).await;
                                }
                                if session.background_tasks.is_empty() {
                                    skipped_lines.clear();
                                } else {
                                    // One of them may wait for an answer the user will not give.
                                    for refusal in claude_requests.refuse_all() {
                                        let _ = write_claude_line(&mut pipe, &refusal).await;
                                    }
                                }
                            }
                            if let Some(snapshot) = read_claude_context_usage(
                                &mut pipe,
                                lines,
                                &mut skipped_lines,
                                CLAUDE_CONTEXT_USAGE_TIMEOUT,
                            )
                            .await
                            {
                                emit_activity(
                                    &req.state, &req.thread_id, &req.turn_id, "info",
                                    "context-window.updated", "Claude usage updated", snapshot,
                                );
                            }
                            claude_live_stdin = Some(pipe);
                        }
                        if !claude_reusable {
                            let _ = child.kill().await;
                            members.kill();
                        }
                        break;
                    }
                    (control_id, answer) = claude_requests.answered() => {
                        let mut never = false;
                        let allow_all = claude_session.as_mut().map_or(&mut never, |s| &mut s.allow_all);
                        let reply = claude_requests.reply(&req.runtime_mode, allow_all, &control_id, answer);
                        if let (Some(reply), Some(pipe)) = (reply, claude_live_stdin.as_mut()) {
                            let sent = write_claude_line(pipe, &reply.frame).await;
                            reply.settle(asker, sent);
                        }
                    }
                    _ = workflow_tick.tick(), if claude_notices.has_workflows() => {
                        for notice in claude_notices.poll_workflows() {
                            emit_notice(&req, notice);
                        }
                    }
                    Some(request) = tasks_rx.recv(), if claude_live_stdin.is_some() => {
                        let call = |id: &str| claude_agents.current_call(id).to_string();
                        let frame = claude_task_requests.request(
                            request,
                            &claude_notices,
                            call,
                            |id| claude_calls.call(id).or_else(|| child_streams.call(id)).is_some(),
                        );
                        send_task_request(&mut claude_live_stdin, &mut claude_task_requests, frame).await;
                    }
                    () = tokio::time::sleep_until(background_deadline), if claude_waited_for_tasks && claude_unanswered.is_empty() && claude_live_stdin.is_some() => {
                        close_claude_input(&mut claude_live_stdin, &mut steer_rx, &mut tasks_rx, &mut claude_unanswered).await;
                    }
                    Some(steer) = steer_rx.recv(), if claude_live_stdin.is_some() => {
                        if let Some(ref mut pipe) = claude_live_stdin {
                            write_claude_steer(pipe, steer, &mut claude_unanswered).await;
                        }
                    }
                    next_line = async {
                        match skipped_lines.pop_front() {
                            Some(line) => Ok(Some(line)),
                            None => lines.next_line().await,
                        }
                    } => {
                        match next_line {
                            Ok(Some(line)) => {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                if let Ok(mut val) = serde_json::from_str::<Value>(trimmed) {
                                    match provider.as_str() {
                                        "claudeAgent" => {
                                            if let Some(sid) = val.get("session_id").and_then(Value::as_str) {
                                                if !sid.trim().is_empty() {
                                                    observed_resume_id = Some(sid.to_string());
                                                }
                                            }
                                            if val["type"] == "assistant" && val["parent_tool_use_id"].is_null() {
                                                claude_last_assistant = val["uuid"].as_str().map(str::to_string);
                                            } else if val["type"] == "system" && val["subtype"] == "compact_boundary" {
                                                claude_compacted = true;
                                                let left = val["compact_metadata"]["post_tokens"].as_f64();
                                                claude_processes.compactions.reset(&req.thread_id, left.unwrap_or(0.0));
                                            } else if val["type"] == "system" && val["subtype"] == "init" {
                                                if let Some(swap) = claude_copy.as_mut().filter(|swap| !swap.taken) {
                                                    if val["session_id"] == swap.copy.copy_id.as_str() {
                                                        swap.take(&req, &instance_id);
                                                    }
                                                }
                                            }
                                            let mut work = claude_live::ClaudeWork {
                                                subagents: &mut subagents,
                                                children: &mut child_streams,
                                                notices: &mut claude_notices,
                                                calls: &mut claude_calls,
                                                agents: &mut claude_agents,
                                                reply: Some(&mut claude_reply),
                                            };
                                            if let Some(answer) = claude_hooks::answer(&req, &mut work, &val) {
                                                if let Some(pipe) = claude_live_stdin.as_mut() {
                                                    let _ = write_claude_line(pipe, &answer).await;
                                                }
                                                continue;
                                            }
                                            if !route_claude_line(&req, &mut work, &mut val) {
                                                continue;
                                            }
                                            let ev_type = val.get("type").and_then(Value::as_str).unwrap_or("");
                                            if matches!(ev_type, "assistant" | "stream_event") && claude_unanswered.is_empty() {
                                                claude_own_answer = true;
                                            }
                                            claude_reply.on_line(&val);
                                            let waited = claude_task_requests.on_line(&val);
                                            send_task_request(&mut claude_live_stdin, &mut claude_task_requests, waited).await;
                                            match ev_type {
                                                "command_lifecycle" => {
                                                    note_claude_reads(&req, &mut claude_unanswered, &val).await;
                                                }
                                                "control_request" | "control_cancel_request" => {
                                                    let allow_all = claude_session.as_ref().is_some_and(|s| s.allow_all);
                                                    let answer = claude_requests.on_line(asker, allow_all, &val).await;
                                                    if let (Some(answer), Some(pipe)) = (answer, claude_live_stdin.as_mut()) {
                                                        let _ = write_claude_line(pipe, &answer).await;
                                                    }
                                                }
                                                "stream_event" => {
                                                    let inner = val.get("event");
                                                    let inner_type = inner.and_then(|e| e.get("type")).and_then(Value::as_str).unwrap_or("");
                                                    // A cancelled turn may never receive the aggregate result.
                                                    // Flow accounting takes the maximum per turn across snapshots.
                                                    if inner_type == "message_start" {
                                                        if let Some(usage) = inner.and_then(|e| e.pointer("/message/usage"))
                                                            .filter(|u| u["input_tokens"].as_u64().is_some()) {
                                                            // TypeScript's per-call snapshot (`normalizeClaudeTokenUsage`,
                                                            // `tokenAccountingVersion: 1`), keeping the raw `usage` that
                                                            // flow accounting sums per turn.
                                                            let mut payload = crate::token_usage::normalize_claude_token_usage(
                                                                usage,
                                                                claude_session.as_ref().and_then(|s| s.context_window),
                                                            )
                                                            .and_then(|snapshot| {
                                                                crate::token_usage::context_window_payload(
                                                                    snapshot,
                                                                    "claudeAgent",
                                                                    observed_resume_id.as_deref(),
                                                                )
                                                            })
                                                            .unwrap_or_else(|| json!({}));
                                                            payload["tokenAccountingVersion"] = json!(1);
                                                            payload["usage"] = usage.clone();
                                                            if let Some(id) = inner.and_then(|e| e.pointer("/message/id")).and_then(Value::as_str) {
                                                                let request = crate::claude_cache::Request {
                                                                    usage,
                                                                    message_id: id,
                                                                    observed_at: &now_iso(),
                                                                    session_id: observed_resume_id.as_deref(),
                                                                    model: model.as_deref(),
                                                                };
                                                                let seen = crate::claude_cache::after_request(&request, claude_cache.as_ref());
                                                                payload["claudeCache"] = seen.clone();
                                                                claude_cache = Some(seen);
                                                            }
                                                            emit_activity(
                                                                &req.state, &req.thread_id, &req.turn_id, "info",
                                                                "context-window.updated", "Claude usage updated",
                                                                payload,
                                                            );
                                                        }
                                                    }
                                                    if inner_type == "content_block_start" || inner_type == "content_block_stop" {
                                                        // Each thinking block gets its own row; a block
                                                        // boundary settles the one still open.
                                                        if let Some(row) = reasoning.settle("completed") {
                                                            emit_reasoning_activity(&req.state, &req.thread_id, &req.turn_id, &row);
                                                        }
                                                    }
                                                    let block_type = inner
                                                        .and_then(|e| e.pointer("/content_block/type"))
                                                        .and_then(Value::as_str);
                                                    if inner_type == "content_block_start" && block_type == Some("text") {
                                                        // Text after thinking or tool calls is its own message, placed
                                                        // after those rows, instead of being glued onto earlier text.
                                                        if !accumulated_text.is_empty() {
                                                            seal_assistant_message(
                                                                &req.state,
                                                                &req.thread_id,
                                                                &req.turn_id,
                                                                &assistant_msg_id,
                                                                &assistant_created_at,
                                                                &accumulated_text,
                                                            );
                                                            claude_sealed_output = true;
                                                            accumulated_text.clear();
                                                            assistant_msg_id = format!("msg-{}", Uuid::new_v4());
                                                        }
                                                        assistant_created_at = now_iso();
                                                    }
                                                    if inner_type == "content_block_delta" {
                                                        let delta_obj = inner.and_then(|e| e.get("delta"));
                                                        let delta_type = delta_obj.and_then(|d| d.get("type")).and_then(Value::as_str);
                                                        if delta_type == Some("text_delta") {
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
                                                        } else if delta_type == Some("thinking_delta") {
                                                            if let Some(txt) = delta_obj.and_then(|d| d.get("thinking")).and_then(Value::as_str) {
                                                                if !txt.is_empty() {
                                                                    claude_thinking_streamed = true;
                                                                    if let Some(row) = reasoning.push(txt, &now_iso(), std::time::Instant::now()) {
                                                                        emit_reasoning_activity(&req.state, &req.thread_id, &req.turn_id, &row);
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                                "system" => {
                                                    if let Some(session) = claude_session.as_mut() {
                                                        match val["subtype"].as_str() {
                                                            Some("init") => {
                                                                // An answer nobody asked for here: an event woke Claude.
                                                                if claude_answered {
                                                                    emit_monitor_events(&req, &mut monitor_events, &val);
                                                                }
                                                                if let Some(state) = fast_mode_change(&mut session.fast_mode, &val) {
                                                                    emit_fast_mode_state(&req.state, &req.thread_id, &req.turn_id, state);
                                                                }
                                                            }
                                                            // A commit, checkout or rebase in the middle of a turn.
                                                            Some("vcs_state_changed") => {
                                                                if let Some(checkout) = &checkout {
                                                                    checkout.refresh(val["cwd"].as_str()).await;
                                                                }
                                                            }
                                                            // The full list of what still runs in the background.
                                                            Some("background_tasks_changed") => {
                                                                session.hear_tasks(&val);
                                                                // Claude reports on them if it has to, and ends.
                                                                if claude_waited_for_tasks && session.background_tasks.is_empty() && claude_unanswered.is_empty() {
                                                                    close_claude_input(
                                                                        &mut claude_live_stdin,
                                                                        &mut steer_rx,
                                                                        &mut tasks_rx,
                                                                        &mut claude_unanswered,
                                                                    )
                                                                    .await;
                                                                }
                                                            }
                                                            _ => {}
                                                        }
                                                    }
                                                }
                                                "conversation_reset" => {
                                                    if let Some(session) = claude_session.as_mut() {
                                                        session.usage.conversation_reset();
                                                    }
                                                    claude_cache = None;
                                                }
                                                "assistant" => {
                                                    if let Some(session) = claude_session.as_mut() {
                                                        session.usage.on_assistant(&val);
                                                    }
                                                    // The response is complete here, so its usage is final.
                                                    let message = &val["message"];
                                                    if let (Some(id), true) = (message["id"].as_str(), message["usage"]["input_tokens"].is_u64()) {
                                                        let request = crate::claude_cache::Request {
                                                            usage: &message["usage"],
                                                            message_id: id,
                                                            observed_at: &now_iso(),
                                                            session_id: observed_resume_id.as_deref(),
                                                            model: model.as_deref(),
                                                        };
                                                        claude_cache = Some(crate::claude_cache::after_request(&request, claude_cache.as_ref()));
                                                    }
                                                    claude_account_error |= val["error"]
                                                        .as_str()
                                                        .is_some_and(claude_live::is_account_error);
                                                    if let Some(code) = val["error"].as_str() {
                                                        claude_assistant_error = Some(code.to_string());
                                                    }
                                                    if let Some(blocks) = val.pointer("/message/content").and_then(Value::as_array) {
                                                        for blk in blocks {
                                                            let btype = blk.get("type").and_then(Value::as_str).unwrap_or("");
                                                            if btype == "thinking" && !claude_thinking_streamed {
                                                                // Without partial deltas the snapshot is the only copy.
                                                                if let Some(txt) = blk.get("thinking").and_then(Value::as_str) {
                                                                    let _ = reasoning.settle("completed");
                                                                    let _ = reasoning.push(txt, &now_iso(), std::time::Instant::now());
                                                                    if let Some(row) = reasoning.settle("completed") {
                                                                        emit_reasoning_activity(&req.state, &req.thread_id, &req.turn_id, &row);
                                                                    }
                                                                }
                                                            }
                                                            if btype == "tool_use" {
                                                                let tool_name = blk.get("name").and_then(Value::as_str).unwrap_or("tool");
                                                                let input = blk.get("input").cloned().unwrap_or_else(|| json!({}));
                                                                if claude_requests::is_client_surfaced_tool(tool_name) {
                                                                    continue;
                                                                }
                                                                // A subagent keeps its own list.
                                                                if val["parent_tool_use_id"].is_null() && tool_name == "TodoWrite" {
                                                                    if let Some(tasks) = crate::task_lists::from_claude_todos(&input) {
                                                                        emit_tasks(&req.state, &req.thread_id, &req.turn_id, tasks);
                                                                    }
                                                                }
                                                                if let Some(row) = claude_calls.started(blk) {
                                                                    emit_tool_row(&req.state, &req.thread_id, &req.turn_id, row);
                                                                }
                                                                native_subagents::handle_claude_tool_use(&req.state, &mut subagents, blk, None);
                                                            } else if btype == "text" && !emitted_streaming_delta {
                                                                if let Some(txt) = blk.get("text").and_then(Value::as_str) {
                                                                    if !txt.is_empty() && !accumulated_text.ends_with(txt) {
                                                                        if !accumulated_text.is_empty() {
                                                                            seal_assistant_message(
                                                                                &req.state,
                                                                                &req.thread_id,
                                                                                &req.turn_id,
                                                                                &assistant_msg_id,
                                                                                &assistant_created_at,
                                                                                &accumulated_text,
                                                                            );
                                                                            claude_sealed_output = true;
                                                                            accumulated_text.clear();
                                                                            assistant_msg_id = format!("msg-{}", Uuid::new_v4());
                                                                        }
                                                                        if accumulated_text.is_empty() {
                                                                            assistant_created_at = now_iso();
                                                                        }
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
                                                "user" => {
                                                    if let Some(blocks) = val.pointer("/message/content").and_then(Value::as_array) {
                                                        for blk in blocks {
                                                            if blk.get("type").and_then(Value::as_str) == Some("tool_result") {
                                                                let Some(done) = claude_calls.finished(blk, &val["tool_use_result"]) else {
                                                                    continue;
                                                                };
                                                                let ended = native_subagents::claude_subagent_result(&done, blk);
                                                                if let (Some(status), Some(id)) = (ended, blk["tool_use_id"].as_str()) {
                                                                    end_claude_subagent(&req, &mut subagents, &mut child_streams, id, status);
                                                                }
                                                                if let Some(row) = done.row {
                                                                    emit_tool_row(&req.state, &req.thread_id, &req.turn_id, row);
                                                                }
                                                                if done.tool == "Workflow" {
                                                                    let said = crate::tool_rows::result_text(blk);
                                                                    let launch = crate::claude_workflows::launch(&val["tool_use_result"], &said);
                                                                    if let Some(notice) = launch.and_then(|l| claude_notices.workflow_launched(&l)) {
                                                                        emit_notice(&req, notice);
                                                                    }
                                                                }
                                                                if blk["is_error"] != true
                                                                    && val["parent_tool_use_id"].is_null()
                                                                    && crate::task_lists::ClaudeTasks::is_tool(&done.tool)
                                                                    && claude_tasks.apply(&done.tool, &done.input, &val["tool_use_result"], &blk["content"])
                                                                {
                                                                    emit_tasks(&req.state, &req.thread_id, &req.turn_id, claude_tasks.payload());
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                                "result" => {
                                                    if let Some(lines) = claude_reply.answer(&val) {
                                                        for line in lines.into_iter().rev() {
                                                            skipped_lines.push_front(line);
                                                        }
                                                        continue;
                                                    }
                                                    if let Some(session) = claude_session.as_mut() {
                                                        session.usage.on_result(&val);
                                                        claude_fast_mode = fast_mode_change(&mut session.fast_mode, &val)
                                                            .or(claude_fast_mode.take());
                                                        // TypeScript `maxClaudeContextWindowFromModelUsage`: later calls
                                                        // in this process are measured against the largest window.
                                                        let window = val["modelUsage"]
                                                            .as_object()
                                                            .into_iter()
                                                            .flat_map(|models| models.values())
                                                            .filter_map(|m| m["contextWindow"].as_f64())
                                                            .filter(|w| w.is_finite() && *w > 0.0)
                                                            .reduce(f64::max);
                                                        session.context_window = match (session.context_window, window) {
                                                            (Some(known), Some(window)) => Some(known.max(window)),
                                                            (known, window) => known.or(window),
                                                        };
                                                    }
                                                    if let Some(usage) = val.get("usage") {
                                                        emit_activity(
                                                            &req.state,
                                                            &req.thread_id,
                                                            &req.turn_id,
                                                            "info",
                                                            "context-window.updated",
                                                            "Claude usage updated",
                                                            json!({ "usage": usage }),
                                                        );
                                                    }
                                                    // Claude also ends the turns that news of a background task
                                                    // starts, even before it reads the prompt; those answer nobody.
                                                    let answers = claude_unanswered.on_result(&val);
                                                    claude_answered |= answers;
                                                    note_claude_reads(&req, &mut claude_unanswered, &val).await;
                                                    claude_own_answer = false;
                                                    let stray = !answers && !claude_unanswered.is_empty();
                                                    if stray {
                                                        // Its outcome is not this turn's.
                                                    } else if val.get("is_error").and_then(Value::as_bool) == Some(true) {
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
                                                        claude_account_error |= claude_login::is_expired(&msg);
                                                        stream_error = Some(msg);
                                                    } else if let Some(res) = val.get("result").and_then(Value::as_str) {
                                                        if !res.trim().is_empty() {
                                                            final_result_text = Some(res.to_string());
                                                        }
                                                    }
                                                    let answered_all = claude_unanswered.is_empty();
                                                    if let Some(mut pipe) = claude_live_stdin.take_if(|_| answered_all) {
                                                        // Last expected answer: hand over any steer that raced in, otherwise
                                                        // the turn ends and the process waits for the next.
                                                        deliver_claude_steers(&mut steer_rx, &mut pipe, &mut claude_unanswered).await;
                                                        if claude_unanswered.is_empty() {
                                                            // TypeScript reads Claude's own context usage after each
                                                            // turn: it carries the window, the auto-compact threshold,
                                                            // and whether Claude compacts by itself.
                                                            if let Some(mut snapshot) = read_claude_context_usage(
                                                                &mut pipe,
                                                                lines,
                                                                &mut skipped_lines,
                                                                CLAUDE_CONTEXT_USAGE_TIMEOUT,
                                                            )
                                                            .await
                                                            {
                                                                claude_window = snapshot["lastUsedTokens"]
                                                                    .as_f64()
                                                                    .zip(snapshot["autoCompactThreshold"].as_f64())
                                                                    .filter(|_| snapshot["compactsAutomatically"] == true);
                                                                if let Some(seen) = &claude_cache {
                                                                    snapshot["claudeCache"] = seen.clone();
                                                                }
                                                                emit_activity(
                                                                    &req.state, &req.thread_id, &req.turn_id, "info",
                                                                    "context-window.updated", "Claude usage updated", snapshot,
                                                                );
                                                            }
                                                            let tasks = claude_session.as_ref().is_some_and(|s| !s.background_tasks.is_empty());
                                                            claude_live_stdin = Some(pipe);
                                                            if tasks && waits_for_tasks && !claude_account_error {
                                                                // Background tasks report in this turn. Until then the user
                                                                // can stop them, and Claude still takes steers.
                                                                claude_waited_for_tasks = true;
                                                                background_deadline =
                                                                    tokio::time::Instant::now() + claude_live::BACKGROUND_LIMIT;
                                                            } else if claude_waited_for_tasks || claude_account_error {
                                                                close_claude_input(
                                                                    &mut claude_live_stdin,
                                                                    &mut steer_rx,
                                                                    &mut tasks_rx,
                                                                    &mut claude_unanswered,
                                                                )
                                                                .await;
                                                            } else {
                                                                // Background tasks go on without the turn.
                                                                claude_may_leave = true;
                                                            }
                                                        } else {
                                                            claude_live_stdin = Some(pipe);
                                                        }
                                                    }
                                                    if claude_unanswered.is_empty() {
                                                        // The turn ends here, or goes on with the background tasks.
                                                    } else if stream_error.is_none() {
                                                        // A steered follow-up comes next: seal this answer as its
                                                        // own message so the follow-up lands after the steer.
                                                        let sealed_text = if accumulated_text.trim().is_empty() {
                                                            final_result_text.take().unwrap_or_default()
                                                        } else {
                                                            std::mem::take(&mut accumulated_text)
                                                        };
                                                        if !sealed_text.trim().is_empty() {
                                                            seal_assistant_message(
                                                                &req.state,
                                                                &req.thread_id,
                                                                &req.turn_id,
                                                                &assistant_msg_id,
                                                                &assistant_created_at,
                                                                &sealed_text,
                                                            );
                                                            claude_sealed_output = true;
                                                        }
                                                        accumulated_text.clear();
                                                        final_result_text = None;
                                                        emitted_streaming_delta = false;
                                                        assistant_msg_id = format!("msg-{}", Uuid::new_v4());
                                                        assistant_created_at = now_iso();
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
                                                "user" => {
                                                    if let Some(blocks) = val.pointer("/message/content").and_then(Value::as_array) {
                                                        for blk in blocks {
                                                            if blk.get("type").and_then(Value::as_str) == Some("tool_result") {
                                                                if let Some(row) = crate::tool_rows::unnamed_result(blk) {
                                                                    emit_tool_row(&req.state, &req.thread_id, &req.turn_id, row);
                                                                }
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
                                                                if let Some(ref mut prev) = final_result_text {
                                                                    if !prev.ends_with(txt) {
                                                                        prev.push_str("\n\n");
                                                                        prev.push_str(txt);
                                                                    }
                                                                } else {
                                                                    final_result_text = Some(txt.to_string());
                                                                }
                                                            }
                                                        }
                                                    } else if let Some(row) = crate::tool_rows::codex_row(
                                                        ev_type == "item.completed",
                                                        &json!({ "item": item }),
                                                    ) {
                                                        emit_tool_row(&req.state, &req.thread_id, &req.turn_id, row);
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

        if claude_reusable {
            exit_status = Ok(std::process::ExitStatus::default());
        } else {
            drop(claude_live_stdin.take());
            exit_status = child.wait().await;
        }
        turn_accounting = claude_session
            .as_mut()
            .map(|session| session.usage.finish_turn());
        claude_cut_off = provider == "claudeAgent"
            && !(claude_reusable && claude_answered)
            && (!claude_answered || claude_was_cut_off(turn_accounting.as_ref()));
        let finished = !interrupted && stream_error.is_none() && !claude_cut_off;
        let ended = match (interrupted || claude_cut_off, finished) {
            (true, _) => "stopped",
            (_, true) => "completed",
            _ => "failed",
        };
        let works_on = claude_reusable
            && claude_session
                .as_ref()
                .is_some_and(|session| !session.background_tasks.is_empty());
        if !works_on {
            for notice in claude_notices.finish(ended) {
                emit_notice(&req, notice);
            }
        }
        // The turn waited for these, so they do not outlive it.
        for id in claude_calls.open_subagents() {
            end_claude_subagent(&req, &mut subagents, &mut child_streams, &id, ended);
        }
        for row in claude_calls.close(finished) {
            emit_tool_row(&req.state, &req.thread_id, &req.turn_id, row);
        }

        // Self-heal stale/unpersisted resume IDs (e.g., if turn 1 was interrupted before the CLI
        // saved a session file): clear the stale cursor and retry once as a fresh session.
        let failed_before_output = !interrupted
            && !claude_sealed_output
            && accumulated_text.trim().is_empty()
            && final_result_text.is_none()
            && (stream_error.is_some() || exit_status.as_ref().map_or(true, |st| !st.success()));
        // A live process can die while it waits. Its conversation is intact, so a new process
        // resumes it; nothing of this turn was answered yet.
        let died_idle = reused_claude
            && !interrupted
            && !claude_reusable
            && !claude_answered
            && !claude_sealed_output
            && accumulated_text.trim().is_empty();
        if let (true, false, Some(stdin), Some(lines), Some(mut session)) = (
            claude_reusable,
            failed_before_output && !works_on && !woken,
            claude_live_stdin.take(),
            stdout_lines.take(),
            claude_session.take(),
        ) {
            if observed_resume_id.is_some() {
                session.session_id.clone_from(&observed_resume_id);
            }
            stderr_text = stderr.take();
            settled_claude = Some(claude_live::ClaudeProcess {
                child,
                tree,
                stdin,
                lines,
                stderr,
                stderr_task,
                session,
                background: None,
            });
            break;
        }
        // A process that answered but cannot be kept has its stdin closed above.
        if claude_reusable {
            tree.kill();
            let _ = child.kill().await;
        }
        let _ = stderr_task.await;
        stderr_text = stderr.take();
        login_expired = provider == "claudeAgent"
            && !interrupted
            && {
                let error = stream_error.as_deref().unwrap_or(&stderr_text);
                claude_login::is_expired(error)
                    || claude_login::is_refused(claude_assistant_error.as_deref(), error)
            }
            && claude_login::uses_saved_login(&req.state.config, &settings, &instance_id);
        if woken {
            break;
        }
        if died_idle {
            continue;
        }
        if login_expired {
            // Another process may have been renewing the login, so one more start can work. The
            // conversation is intact and must not be dropped as below.
            if failed_before_output && !login_retried {
                login_retried = true;
                continue;
            }
            break;
        }
        // Older Claude CLIs do not know every flag and name one at a time; start again without it.
        if provider == "claudeAgent"
            && failed_before_output
            && remember_claude_rejected_flag(&bin_path, &stderr_text)
        {
            continue;
        }
        if let Some(swap) = claude_copy.take_if(|_| failed_before_output) {
            // The conversation itself is untouched, so the turn continues that instead.
            (current_resume_id, claude_cache, claude_agents) = swap.undo(&req, &instance_id);
            continue;
        }
        if !retried && !reused_claude && current_resume_id.is_some() && failed_before_output {
            retried = true;
            if provider == "claudeAgent" {
                forget_claude_session(&req.state, &req.thread_id);
                claude_generation = claude_processes.generation(&req.thread_id);
                claude_agents = Default::default();
            }
            if let Some(db) = &req.state.db {
                if let Ok(guard) = db.lock() {
                    let _ = guard.clear_provider_session_runtime(&req.thread_id);
                }
            }
            current_resume_id = None;
            history::bring_along(&mut req, &carried);
            // The tasks and the cache belonged to the conversation that is gone.
            claude_cache = None;
            if claude_tasks != Default::default() {
                claude_tasks = Default::default();
                emit_tasks(&req.state, &req.thread_id, &req.turn_id, claude_tasks.payload());
            }
            continue;
        }
        break;
    }
    let finished = !interrupted && stream_error.is_none() && !claude_cut_off;
    // What runs in the background goes on while the thread waits for its next turn.
    let works_on = settled_claude
        .as_ref()
        .is_some_and(|process| !process.session.background_tasks.is_empty());
    if !works_on {
        child_streams.flush(
            &req.state,
            finished,
            &seal_segment_message,
            &emit_reasoning_activity,
            &emit_activity,
        );
        subagents.settle_all(&req.state, if finished { "completed" } else { "stopped" });
    }

    let reasoning_status = if finished { "completed" } else { "failed" };
    if let Some(row) = reasoning.settle(reasoning_status) {
        emit_reasoning_activity(&req.state, &req.thread_id, &req.turn_id, &row);
    }

    if provider == "claudeAgent" {
        claude_processes.keep_agents(&req.thread_id, claude_generation, claude_agents.clone());
    }

    // The conversation was dropped (stop, revert, delete) while this turn ran, so neither its
    // resume cursor nor its process may reach the next turn.
    let conversation_dropped = provider == "claudeAgent"
        && claude_processes.generation(&req.thread_id) != claude_generation;
    // Before the turn is released: the next one may start right after and looks for both.
    if let Some(mut process) = settled_claude.take() {
        if let Some(sid) = process
            .session
            .session_id
            .as_deref()
            .filter(|_| !conversation_dropped)
        {
            save_persisted_resume_id(
                &req.state,
                &req.thread_id,
                &provider,
                &instance_id,
                &req.runtime_mode,
                sid,
            );
        }
        let ended = process.session.session_id.clone().zip(claude_last_assistant);
        if let (Some(launch), Some((used, threshold)), Some((session_id, assistant_uuid)), Some(model)) =
            (claude_launched, claude_window, ended, claude_options.model.clone())
        {
            let compactions = &claude_processes.compactions;
            if finished
                && !conversation_dropped
                && !claude_compacted
                && !works_on
                && ordinary_prompt
                && !claude_tasks.is_unfinished()
                && compactions.observe(&req.thread_id, used, threshold)
                && claude_compaction::allow_copy(&mut process, &launch).await
            {
                let cut = claude_compaction::Cut {
                    session_id,
                    assistant_uuid,
                    threshold,
                    model_selection: req.model_selection.clone(),
                };
                compactions.start(&req.thread_id, launch, cut, model);
            }
        }
        process.background = Some(Box::new(claude_live::Background {
            turn: req.without_prompt(),
            subagents,
            children: child_streams,
            notices: claude_notices,
            calls: claude_calls,
            agents: claude_agents,
            requests: claude_task_requests,
            monitor_events,
            skipped: skipped_lines,
            opening: None,
        }));
        claude_live::park(&req.state, &req.thread_id, process);
    }

    req.state
        .turn_runtime
        .finish_active_turn(&req.state, &req.thread_id, &req.turn_id)
        .await;
    req.state
        .active_turn_cancels
        .lock()
        .await
        .remove(&req.thread_id);

    let final_text = if !accumulated_text.trim().is_empty() {
        accumulated_text.clone()
    } else if let Some(ref res) = final_result_text {
        res.clone()
    } else {
        String::new()
    };

    let (mut session_status, mut turn_state, last_error) = if interrupted {
        ("interrupted", "interrupted", None)
    } else if let Some(err_msg) = stream_error {
        ("error", "error", Some(err_msg))
    } else {
        match exit_status {
            Ok(st) if claude_cut_off && (st.success() || was_asked_to_stop(st)) => {
                ("interrupted", "interrupted", None)
            }
            Ok(st) if st.success() || (!claude_cut_off && !final_text.trim().is_empty()) => {
                ("ready", "completed", None)
            }
            Ok(st) => {
                let detail = stderr_text.trim();
                let msg = if !detail.is_empty() {
                    format!("{provider} exited with error: {detail}")
                } else {
                    format!("{provider} exited with status {:?}", st.code())
                };
                ("error", "error", Some(msg))
            }
            Err(e) => (
                "error",
                "error",
                Some(format!("Provider process error: {e}")),
            ),
        }
    };

    let login_expired = login_expired && turn_state == "error";
    let mut last_error = if login_expired {
        turn_accounting = Some(claude_login::with_error_code(turn_accounting));
        Some(claude_login::MESSAGE.to_string())
    } else {
        last_error
    };

    // Only persist a newly observed session/conversation ID once the turn actually succeeded or
    // produced output so an interrupted first turn never poisons subsequent turns with a dead `--resume`.
    // OpenCode has a session on disk before the first prompt, so its id is never a dead one.
    let durable_session = provider == "opencode";
    if let Some(ref sid) = observed_resume_id {
        if !conversation_dropped
            && (turn_state == "completed" || !final_text.trim().is_empty() || durable_session)
        {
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

    if provider == "claudeAgent" && !conversation_dropped {
        if let Some(db) = req.state.db.as_ref().and_then(|db| db.lock().ok()) {
            let saved = claude_tasks.saved();
            let _ = db.set_provider_cursor_field(&req.thread_id, "claudeAgent", "trackedTasks", &saved);
            let saved = json!(claude_cache);
            let _ = db.set_provider_cursor_field(&req.thread_id, "claudeAgent", "claudeCache", &saved);
        }
    }

    let completed_at = now_iso();
    let has_assistant_msg = !final_text.is_empty() || emitted_streaming_delta;
    if has_assistant_msg {
        save_answer(
            &req.state,
            &req.thread_id,
            &req.turn_id,
            &assistant_msg_id,
            &assistant_created_at,
            &completed_at,
            &final_text,
        );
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
    if let Some(error) = req.state.turn_runtime.take_unsaved_answer(&req.turn_id) {
        (session_status, turn_state) = ("error", "error");
        last_error.get_or_insert_with(|| {
            format!("Saint could not save this answer, so it is gone after a restart: {error}")
        });
    }

    if let Some(ref err_msg) = last_error {
        let mut payload = json!({ "provider": provider });
        if login_expired {
            payload = claude_login::with_error_code(Some(payload));
        }
        emit_activity(
            &req.state,
            &req.thread_id,
            &req.turn_id,
            "error",
            "runtime.error",
            err_msg,
            payload,
        );
    }

    // Persist turn completion + real non-destructive git checkpoint summary so `latestTurn`,
    // `getTurnDiff`, and `thread.checkpoint.revert` operate on real git refs when inside a repo.
    let checkpoint_count = req
        .state
        .db
        .as_ref()
        .and_then(|db| {
            db.lock()
                .ok()?
                .next_checkpoint_turn_count(&req.thread_id)
                .ok()
        })
        .unwrap_or(1);
    // TS CheckpointReactor captures every settled turn, so a failed or interrupted
    // turn still records what it changed; its status says how far it got
    // (checkpointStatusFromRuntime: failed -> error, interrupted -> missing).
    let checkpoint_status = match turn_state {
        "error" => "error",
        "interrupted" => "missing",
        _ => "ready",
    };
    let (checkpoint_ref, checkpoint_files) = {
        if let Some(ref cwd_str) = req.cwd {
            let cwd_path = PathBuf::from(cwd_str);
            let tid_clone = req.thread_id.clone();
            let turn_clone = req.turn_id.clone();
            tokio::task::spawn_blocking(move || {
                crate::git_checkpoints::capture_turn_end(
                    &cwd_path,
                    &tid_clone,
                    &turn_clone,
                    checkpoint_count,
                )
            })
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| (format!("turn-{checkpoint_count}"), Vec::new()))
        } else {
            (format!("turn-{checkpoint_count}"), Vec::new())
        }
    };
    let checkpoint_files_json = Value::Array(checkpoint_files.clone()).to_string();
    let assistant_id_opt = has_assistant_msg.then_some(assistant_msg_id.as_str());

    if let Some(db) = &req.state.db {
        if let Ok(guard) = db.lock() {
            crate::runtime_journal::record_turn_completed(
                &guard,
                &req.thread_id,
                &req.turn_id,
                &completed_at,
                &turn_completed_activity(
                    &provider,
                    turn_state,
                    turn_accounting.clone(),
                    last_error.as_deref(),
                )
                .2,
            );
            let _ = guard.upsert_projection_turn(
                &req.thread_id,
                &req.turn_id,
                None,
                assistant_id_opt,
                turn_state,
                &assistant_created_at,
                Some(&assistant_created_at),
                Some(&completed_at),
                Some(checkpoint_count),
                Some(checkpoint_ref.as_str()),
                Some(checkpoint_status),
                &checkpoint_files_json,
            );
        }
    }

    // TypeScript order: the session settles and the turn completes, then the
    // CheckpointReactor publishes the diff and its `checkpoint.captured` row.
    settle_thread_session(
        &req.state,
        &req.thread_id,
        session_status,
        Some(&provider),
        Some(&instance_id),
        Some(&req.runtime_mode),
        last_error.as_deref(),
    );

    emit_turn_completed_activity(
        &req.state,
        &req.thread_id,
        &req.turn_id,
        &provider,
        turn_state,
        turn_accounting,
        last_error.as_deref(),
    );
    if let Some(state) = claude_fast_mode {
        emit_fast_mode_state(&req.state, &req.thread_id, &req.turn_id, state);
    }
    if let Some(checkout) = checkout {
        checkout.refresh(None).await;
    }
    if let Some(baseline) = hub_baseline {
        baseline
            .record(&req.state, &req.thread_id, &req.turn_id)
            .await;
    }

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
            "status": checkpoint_status,
            "files": checkpoint_files,
            "assistantMessageId": assistant_id_opt,
            "completedAt": completed_at,
        }),
    );
    emit_activity(
        &req.state,
        &req.thread_id,
        &req.turn_id,
        "info",
        "checkpoint.captured",
        "Checkpoint captured",
        json!({ "turnCount": checkpoint_count, "status": checkpoint_status }),
    );

    // Drain the next queued turn sequentially — including steer-queued turns that requested
    // interruption of a non-native-steering provider (`antigravity`, ACP, etc.).
    // (`thread.session.stop` and `thread.delete` clear the queue before cancelling.)
    start_next_turn(&req, turn_state == "completed").await;
}

/// The user message that started the turn, if any, and whether the turn before it failed.
fn effort_inputs(req: &LiveTurnRequest) -> (Option<String>, bool) {
    let inputs = req.state.db.as_ref().and_then(|db| {
        let db = db.lock().ok()?;
        db.turn_context(&req.thread_id, &req.turn_id).ok()?
    });
    let Some((message, previous_failed)) = inputs else {
        return (None, false);
    };
    let text = message.map(|(id, text)| goals::message_input(&id, &text).to_string());
    (text, previous_failed)
}

/// Keeps the thread for a turn until its next one starts, also when the turn panics.
struct OccupiedThread(Arc<AppState>, String, String);

impl OccupiedThread {
    fn hold(req: &LiveTurnRequest) -> Self {
        req.state.turn_runtime.hand_over(&req.thread_id, &req.turn_id);
        Self(req.state.clone(), req.thread_id.clone(), req.turn_id.clone())
    }
}

impl Drop for OccupiedThread {
    fn drop(&mut self) {
        self.0.computer.end_turn(&self.1, &self.2);
        self.0.turn_runtime.release(&self.1, &self.2);
    }
}

/// Waits until the files before the turn are recorded, the first time it is called.
async fn picture_taken(turn_start: &mut Option<tokio::task::JoinHandle<()>>) {
    if let Some(recording) = turn_start.take() {
        let _ = recording.await;
    }
}

/// Remembers the files before the turn, so its changes can be told from the user's own.
fn record_turn_start(req: &LiveTurnRequest) -> tokio::task::JoinHandle<()> {
    let (state, cwd) = (req.state.clone(), req.cwd.as_deref().map(PathBuf::from));
    let (thread_id, turn_id) = (req.thread_id.clone(), req.turn_id.clone());
    tokio::spawn(async move {
        if let Some(cwd) = cwd {
            take_turn_start_picture(&state, cwd, &thread_id, &turn_id).await;
        }
    })
}

async fn take_turn_start_picture(
    state: &Arc<AppState>,
    cwd: PathBuf,
    thread_id: &str,
    turn_id: &str,
) {
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
    // A revert that is under way still moves files.
    drop(state.turn_checkouts.reverting.lock().await);
    let count = {
        let db = state.db.as_ref().and_then(|db| db.lock().ok());
        db.and_then(|db| db.next_checkpoint_turn_count(thread_id).ok())
            .unwrap_or(1)
    };
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (stop, thread, turn) = (
        cancelled.clone(),
        thread_id.to_string(),
        turn_id.to_string(),
    );
    let captured = tokio::task::spawn_blocking(move || {
        if !crate::git_checkpoints::is_repository(&cwd) {
            return Ok(());
        }
        crate::git_checkpoints::capture_turn_start(&cwd, &thread, &turn, count, &stop)
    });
    let reason = match tokio::time::timeout(LIMIT, captured).await {
        Ok(Ok(Ok(()))) => return,
        Ok(Ok(Err(error))) => format!("could not be prepared: {error}"),
        Ok(Err(error)) => format!("could not be prepared: {error}"),
        Err(_) => format!("did not finish within {}ms", LIMIT.as_millis()),
    };
    // The provider starts now; a later picture would hold its edits.
    cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    emit_activity(
        state,
        thread_id,
        turn_id,
        "info",
        "checkpoint.baseline.skipped",
        "Turn continued without checkpoint baseline",
        json!({
            "detail": format!(
                "The pre-turn checkpoint baseline {reason}. The turn continued. Checkpoint diff \
                 and file undo may be unavailable."
            ),
            "checkpointBaseline": "unavailable",
            "studioPreparation": "not-applicable",
        }),
    );
}

/// Starts the next queued turn, or goes on with the thread's goal.
async fn start_next_turn(req: &LiveTurnRequest, completed: bool) {
    let (state, thread_id) = (&req.state, &req.thread_id);
    // The compaction of a review ends here too; the message it was for goes first.
    let next = if cache_review::is_open(state, thread_id) {
        state.turn_runtime.release(thread_id, &req.turn_id);
        None
    } else {
        state.turn_runtime.next_turn(thread_id, &req.turn_id).await
    };
    let followed = next.is_some();
    if let Some(next) = next {
        start_queued_turn_execution(state.clone(), thread_id, next);
    }
    goals::after_turn(state, thread_id, &req.turn_id, completed, followed);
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

/// The folder holding a thread's inline visual documents (TypeScript
/// `inlineVisualThreadDirectory`).
fn inline_visual_thread_dir(state: &AppState, thread_id: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(thread_id.as_bytes());
    state
        .config
        .attachments_dir
        .join("visuals")
        .join(hex::encode(hasher.finalize()))
}

/// Inline visuals live in their own per-thread folder; deleting the thread removes it, as
/// TypeScript's attachment side effects do.
fn remove_inline_visuals(state: &AppState, thread_id: &str) {
    let directory = inline_visual_thread_dir(state, thread_id);
    if let Err(error) = std::fs::remove_dir_all(&directory) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(%thread_id, %error, "could not remove the thread's inline visuals");
        }
    }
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
    let path = inline_visual_thread_dir(state, thread_id).join(format!("{visual_id}.html"));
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

const TURN_DISPATCH_INTERRUPTED_MESSAGE: &str =
    "The connection was interrupted before this message was accepted. Please send it again.";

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
                .unwrap_or_else(|| "Previously rejected.".to_string()),
        }));
    }

    // The composer shows this text when a send's acknowledgement was lost; it matches
    // the TypeScript server so the user is told to send the message again.
    let message = TURN_DISPATCH_INTERRUPTED_MESSAGE;
    let snapshot_sequence = guard.orchestration_max_sequence().unwrap_or(0).max(0);
    guard
        .insert_command_receipt(
            command_id,
            "thread",
            thread_id,
            snapshot_sequence,
            "rejected",
            Some(message),
        )
        .map_err(|e| RpcError::new(e.to_string()))?;
    Ok(json!({
        "status": "rejected",
        "message": message,
    }))
}

#[cfg(test)]
mod claude_flag_tests {
    use super::*;

    #[test]
    fn the_skill_list_is_limited_unless_the_user_chose_its_size() {
        let (name, budget) = SKILL_LIST_BUDGET;
        let set = |env: &[(String, String)], settings: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("settings.json"), settings).unwrap();
            let mut cmd = Command::new("claude");
            limit_skill_list(&mut cmd, env, Some(dir.path().to_path_buf()));
            let mut set = cmd.as_std().get_envs();
            set.any(|(key, value)| key == name && value == Some(budget.as_ref()))
        };
        assert!(set(&[], r#"{"theme":"dark"}"#));
        assert!(!set(&[], r#"{"skillListingBudgetFraction":0.02}"#));
        assert!(!set(&[(name.to_string(), "50000".to_string())], "{}"));
    }

    #[test]
    fn an_old_cli_loses_only_the_flags_it_names() {
        let bin = Path::new("C:/fake/old-claude.cmd");
        for flag in [THINKING_DISPLAY_FLAG, SUBAGENT_TEXT_FLAG, STABLE_PROMPT_FLAG] {
            let stderr = format!("error: unknown option '{flag}'\n");
            assert!(!claude_rejects(bin, flag));
            assert!(remember_claude_rejected_flag(bin, &stderr));
            assert!(claude_rejects(bin, flag));
            // Once is enough: the same failure again has another cause.
            assert!(!remember_claude_rejected_flag(bin, &stderr));
        }
        for stderr in ["error: unknown option '--foo'", "API Error: 529 overloaded"] {
            assert!(!remember_claude_rejected_flag(bin, stderr));
        }
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;
    #[tokio::test]
    async fn connector_access_ends_on_disconnect_or_turn_end() {
        use crate::rpc::server_and_provider::mcp::forward;
        use axum::{
            extract::{Path, State},
            http::{HeaderMap, Method, StatusCode},
        };
        let mut app = AppState::with_db(None, None);
        let root =
            std::env::temp_dir().join(format!("saint-connector-turn-{}", uuid::Uuid::new_v4()));
        let config = Arc::make_mut(&mut app.config);
        config.state_dir = root.clone();
        config.client_scoped = false;
        config.host = "127.0.0.1".into();
        config.public_url = None;
        config.port = 45987;
        let state = Arc::new(app);
        let path = root.join("secrets/mcp-connectors.bin");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            json!({"version":1,"connectors":[{
                "connectorId":"one","name":"Example","serverName":"example_connector",
                "url":"https://example.org/mcp","authKind":"none","status":"connected",
                "createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z"
            }]})
            .to_string(),
        )
        .unwrap();
        let prepare = |writable| {
            prepare_fast_tools_mcp_config("claudeAgent", &state, writable, root.to_str(), None, true)
                .unwrap()
        };
        assert!(prepare(false).connectors.is_empty());
        let turn = prepare(true);
        let cfg: Value = serde_json::from_slice(
            &std::fs::read(turn.temp_config_path.as_ref().unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            cfg["mcpServers"]["example_connector"]["url"],
            "http://127.0.0.1:45987/api/mcp/connectors/one"
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", turn.token).parse().unwrap(),
        );
        let call = || {
            forward(
                State(state.clone()),
                Path("one".into()),
                Method::POST,
                headers.clone(),
                Default::default(),
            )
        };
        std::fs::remove_file(path).unwrap();
        assert_eq!(call().await.unwrap_err(), StatusCode::NOT_FOUND);
        drop(turn);
        assert_eq!(call().await.unwrap_err(), StatusCode::UNAUTHORIZED);
        std::fs::remove_dir(root.join("secrets")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[tokio::test]
    async fn fast_tools_mcp_turn_grants_expire() {
        let mut app = AppState::with_db(None, None);
        Arc::make_mut(&mut app.config).port = 45987;
        let state = Arc::new(app);
        let root = std::env::temp_dir();
        for provider in ["claudeAgent", "codex", "antigravity", "opencode"] {
            let config =
                prepare_fast_tools_mcp_config(provider, &state, false, root.to_str(), None, true)
                    .unwrap();
            let path = config.temp_config_path.clone();
            assert!(state
                .fast_tools_grants
                .lock()
                .unwrap()
                .contains_key(&config.token));
            if provider == "claudeAgent" {
                let json: Value =
                    serde_json::from_slice(&std::fs::read(path.as_ref().unwrap()).unwrap())
                        .unwrap();
                let server = &json["mcpServers"]["saint"];
                assert_eq!(server["url"], config.url);
                // Without it Claude Code drops every call that takes over a minute.
                assert_eq!(server["timeout"], 360_000);
                assert_eq!(
                    server["headers"]["Authorization"],
                    format!("Bearer {}", config.token)
                );
            }
            drop(config);
            assert!(state.fast_tools_grants.lock().unwrap().is_empty());
            if let Some(path) = path {
                assert!(!path.exists());
            }
        }
    }

    #[tokio::test]
    async fn stop_reaches_a_turn_that_has_no_provider_yet() {
        let state = AppState::with_db(None, None);
        let rt = &state.turn_runtime;
        rt.hand_over("t", "turn");
        assert!(rt.cancel_matching_turn(&state, "t", None).await);
        rt.hand_over("t", "turn");
        let (stop, stopped) = oneshot::channel();
        rt.register_active_turn(&state, "t", "turn", stop, None).await;
        assert!(stopped.await.is_ok());
        assert!(!rt.has_active_turn("t").await);
        // It ends there: the next turn runs, and a free thread has nothing to stop.
        rt.hand_over("t", "next");
        let (stop, mut stopped) = oneshot::channel();
        rt.register_active_turn(&state, "t", "next", stop, None).await;
        assert!(stopped.try_recv().is_err() && rt.has_active_turn("t").await);
        rt.finish_active_turn(&state, "t", "next").await;
        rt.release("t", "next");
        assert!(!rt.cancel_matching_turn(&state, "t", None).await);
    }

    #[tokio::test]
    async fn quit_resume_records_only_active_turns_before_interrupting() {
        let mut state = AppState::with_db(None, None);
        let dir = std::env::temp_dir().join(format!("saint-quit-{}", Uuid::new_v4()));
        Arc::make_mut(&mut state.config).state_dir = dir.clone();
        let (tx, rx) = oneshot::channel();
        state
            .turn_runtime
            .register_active_turn(&state, "t", "turn", tx, None)
            .await;
        let request = json!({"threadIds": ["t", "missing", "t"], "continuationPrompt": "continue"});
        std::fs::write(&dir, "blocked").unwrap();
        assert!(prepare_quit_resume(&state, &request).await.is_err());
        assert!(state.turn_runtime.has_active_turn("t").await);
        std::fs::remove_file(&dir).unwrap();
        let result = prepare_quit_resume(&state, &request).await.unwrap();
        assert_eq!(result["recordedThreadIds"], json!(["t"]));
        rx.await.unwrap();
        let path = dir.join("quit-resume.json");
        let record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(record["threads"][0]["turnId"], "turn");
        resume_after_quit(&state).await;
        assert!(!path.exists());
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn tokenizes_and_builds_excerpts() {
        assert_eq!(
            tokenize_thread_search_query("  Foo  bar foo "),
            vec!["foo", "bar"]
        );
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
        assert_eq!(
            settled["message"],
            "The connection was interrupted before this message was accepted. Please send it again."
        );
        // Settling again reads the durable rejection instead of inserting a second one.
        let again = handle_settle_turn_dispatch(&state, &json!({ "command": cmd }))
            .expect("settle unknown again");
        assert_eq!(again["status"], "rejected");
        assert_eq!(again["message"], settled["message"]);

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

#[cfg(test)]
mod ts_parity_tests {
    use super::*;

    fn seed_thread(state: &AppState, thread_id: &str) {
        let now = now_iso();
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.upsert_thread(
            thread_id,
            "p-1",
            "Parity thread",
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

    #[tokio::test]
    async fn a_waiting_message_is_announced_with_the_turn_it_started() {
        let state = AppState::with_db(None, None);
        seed_thread(&state, "t");
        let queued = |message: &str| crate::provider_runtime::QueuedTurnItem {
            command_id: None,
            message_id: message.into(),
            turn_id: "turn-2".into(),
            model_selection: json!({}),
            runtime_mode: "full-access".into(),
            interaction_mode: "default".into(),
            prompt: "with hidden context".into(),
            image_attachments: Vec::new(),
            all_attachment_paths: Vec::new(),
            cwd: None,
            additional_directories: Vec::new(),
            dispatch_origin: None,
            source_proposed_plan: None,
            waits_for_tasks: false,
            joins_live_turn: false,
        };
        let sent_at = "2026-01-01T00:00:00.000Z";
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_thread_message_full(
                "t", "waiting", None, "user", "as typed", false, None, None, None, "native",
                Some("queue"), Some("user"), sent_at, sent_at,
            )
            .unwrap();
        }
        let mut events = state.events.orchestration.subscribe();
        announce_message_turn(&state, "t", &queued(""));
        announce_message_turn(&state, "t", &queued("waiting"));
        let event = serde_json::to_value(events.try_recv().unwrap()).unwrap();
        assert_eq!(event["type"], "thread.message-sent");
        let expected = json!({
            "threadId": "t", "messageId": "waiting", "role": "user", "text": "as typed",
            "turnId": "turn-2", "streaming": false, "source": "native", "startsNewTurn": true,
            "dispatchMode": "queue", "dispatchOrigin": "user",
            "createdAt": sent_at, "updatedAt": sent_at,
        });
        assert_eq!(event["payload"], expected);
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn a_message_of_a_client_whose_clock_was_ahead_goes_back_before_its_answer() {
        let state = AppState::with_db(None, None);
        seed_thread(&state, "t");
        let db = state.db.as_ref().unwrap().lock().unwrap();
        let time = |minute: u32| format!("2026-01-01T00:{minute:02}:00.000Z");
        for (id, sent, began) in [("ahead", 12, 10), ("right", 20, 21)] {
            let (sent, began) = (time(sent), time(began));
            db.upsert_thread_message_full(
                "t", id, None, "user", "hi", false, None, None, None, "native", Some("queue"), Some("user"), &sent, &sent,
            )
            .unwrap();
            db.upsert_projection_turn(
                "t", id, Some(id), None, "completed", &sent, Some(&sent), None, None, None, None, "[]",
            )
            .unwrap();
            db.insert_thread_activity(&format!("a-{id}"), "t", Some(id), "info", "turn.started", "", "{}", None, &began)
                .unwrap();
        }
        assert_eq!(db.put_messages_before_their_turns().unwrap(), 1);
        assert_eq!(db.put_messages_before_their_turns().unwrap(), 0);
        let messages = db.list_thread_messages_json("t").unwrap();
        let sent = messages.iter().map(|message| message["createdAt"].as_str().unwrap()).collect::<Vec<_>>();
        assert_eq!(sent, [time(10), time(20)]);
    }

    #[test]
    fn the_clock_of_a_client_does_not_move_its_messages() {
        let at = |kind: &str, sent: &str| {
            on_server_time(json!({ "type": kind, "createdAt": sent }))["createdAt"].as_str().unwrap().to_string()
        };
        let (ahead, behind) = ("2999-01-01T00:00:00.000Z", "2026-01-01T00:00:00.000Z");
        let before = now_iso();
        for sent in [ahead, behind] {
            let stamped = at("thread.turn.start", sent);
            assert!(before <= stamped && stamped <= now_iso(), "{stamped}");
        }
        assert!(at("thread.create", ahead) <= now_iso());
        assert_eq!(at("thread.create", behind), behind);
        assert_eq!(on_server_time(json!({ "type": "thread.turn.start" })), json!({ "type": "thread.turn.start" }));
    }

    #[tokio::test]
    async fn a_live_turn_marked_as_interrupted_runs_again_and_takes_messages() {
        let state = std::sync::Arc::new(AppState::with_db(None, None));
        seed_thread(&state, "t");
        let at = "2026-01-01T00:00:00.000Z";
        let mark = |turn_state: &str, session: &str| {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_projection_turn(
                "t", "turn-1", None, None, turn_state, at, Some(at), Some(at), None, None, None, "[]",
            )
            .unwrap();
            db.update_thread_latest_turn("t", Some("turn-1"), at).unwrap();
            db.upsert_thread_session(
                "t", session, Some("codex"), Some("codex"), "approval-required", None, None, at,
            )
            .unwrap();
        };
        let shell = || {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.get_thread_shell_json("t").unwrap().unwrap()
        };
        let restore = || startup_recovery::restore_live_turn(&state, "t");

        // Without a live turn, an interrupted one stays as it is.
        mark("interrupted", "interrupted");
        assert!(!restore().await);

        let (steer, mut steered) = mpsc::unbounded_channel();
        let (cancel, _stop) = oneshot::channel();
        assert!(state.turn_runtime.occupy("t", "turn-1"));
        state
            .turn_runtime
            .register_active_turn(&state, "t", "turn-1", cancel, Some(steer))
            .await;
        let send = |id: &str, text: &str| {
            json!({
                "type": "thread.turn.start", "commandId": format!("c-{id}"), "threadId": "t",
                "message": { "messageId": id, "role": "user", "text": text, "attachments": [] },
                "dispatchMode": "queue", "createdAt": at,
            })
        };
        dispatch_command(state.clone(), send("m-1", "are you there")).await.unwrap();
        assert!(steered.try_recv().unwrap().text.contains("are you there"));
        let row = shell();
        assert_eq!(row["session"]["status"], "running");
        assert_eq!(row["session"]["activeTurnId"], "turn-1");
        assert_eq!(row["latestTurn"]["state"], "running");
        assert!(row["latestTurn"]["completedAt"].is_null());

        // The app sees the turn again, so its choice to queue counts.
        dispatch_command(state.clone(), send("m-2", "later")).await.unwrap();
        assert!(steered.try_recv().is_err());
        assert!(state.turn_runtime.has_queued_turns("t").await);
        assert!(!restore().await);

        // A turn that finished or was stopped is not reopened.
        mark("completed", "ready");
        assert!(!restore().await);
        cancel_active_turn(&state, "t").await;
        mark("interrupted", "interrupted");
        assert!(!restore().await);
        assert_eq!(shell()["session"]["status"], "interrupted");
    }

    /// A client refuses a whole conversation in which one quoted reply has no id.
    #[tokio::test]
    async fn quoted_replies_have_an_id_in_new_and_in_stored_messages() {
        let state = std::sync::Arc::new(AppState::with_db(None, None));
        let quote = json!([{ "type": "assistant-selection", "assistantMessageId": "a", "text": "x" }]);
        // Keeps the message waiting, so that no provider starts.
        assert!(state.turn_runtime.occupy("t", "turn-1"));
        let command = json!({
            "type": "thread.turn.start", "commandId": "c", "threadId": "t", "dispatchMode": "queue",
            "message": { "messageId": "new", "role": "user", "text": "why", "attachments": quote },
        });
        dispatch_command(state.clone(), command).await.unwrap();

        let db = state.db.as_ref().unwrap().lock().unwrap();
        let stored = "UPDATE projection_thread_messages SET attachments_json = ?1";
        let id_of = |attachments: &Value| attachments[0]["id"].as_str().map(str::to_string);
        let listed = || id_of(&db.list_thread_messages_json("t").unwrap()[0]["attachments"]);
        let sent = |rewrite: bool| {
            let rows = db.list_thread_orchestration_events_after("t", 0, 100).unwrap();
            let mut row = rows.into_iter().find(|r| r.event_type == "thread.message-sent").unwrap();
            if rewrite {
                let mut payload: Value = serde_json::from_str(&row.payload_json).unwrap();
                payload["attachments"] = quote.clone();
                row.payload_json = payload.to_string();
            }
            id_of(&event_row_to_json(row)["payload"]["attachments"])
        };
        let id = listed().expect("an id");
        assert_eq!(sent(false).as_ref(), Some(&id));
        // As an earlier version stored them.
        db.connection().execute(stored, [quote.to_string()]).unwrap();
        assert_eq!(listed().as_ref(), Some(&id));
        assert_eq!(sent(true).as_ref(), Some(&id));
    }

    #[tokio::test]
    async fn a_queued_message_waits_in_the_database_until_its_turn_or_a_stop() {
        let state = std::sync::Arc::new(AppState::with_db(None, None));
        let waiting = || {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            let rows = db.waiting_messages().unwrap();
            rows.into_iter().map(|w| w.message_id).collect::<Vec<_>>()
        };
        let send = |id: &str| {
            json!({
                "type": "thread.turn.start", "commandId": format!("c-{id}"), "threadId": "t",
                "message": { "messageId": id, "role": "user", "text": id, "attachments": [] },
                "dispatchMode": "queue", "runtimeMode": "approval-required",
            })
        };
        seed_thread(&state, "t");
        assert!(state.turn_runtime.occupy("t", "turn-1"));
        for id in ["m-1", "m-2", "m-3"] {
            dispatch_command(state.clone(), send(id)).await.unwrap();
        }
        assert_eq!(waiting(), ["m-1", "m-2", "m-3"]);
        // One of them carries a plan out.
        let plan = json!({ "id": "plan-1", "turnId": null, "planMarkdown": "# Plan",
            "implementedAt": null, "implementationThreadId": null,
            "createdAt": now_iso(), "updatedAt": now_iso() });
        crate::proposed_plans::upsert(&state, "t", plan);
        let source = json!({ "threadId": "t", "planId": "plan-1" });
        let mut carries_out = send("m-3");
        carries_out["commandId"] = json!("again");
        carries_out["sourceProposedPlan"] = source.clone();
        dispatch_command(state.clone(), carries_out).await.unwrap();

        // The next server puts them back in the same order, and each keeps one row.
        let next = AppState {
            turn_runtime: Default::default(),
            ..(*state).clone()
        };
        assert!(next.turn_runtime.occupy("t", "resumed"));
        startup_recovery::send_waiting_messages(&next).await;
        assert_eq!(waiting(), ["m-1", "m-2", "m-3"]);
        let first = next.turn_runtime.pop_next_queued_turn("t").await.unwrap();
        assert_eq!((first.message_id.as_str(), first.runtime_mode.as_str()), ("m-1", "approval-required"));
        assert!(first.prompt.contains("m-1"));
        next.turn_runtime.pop_next_queued_turn("t").await.unwrap();
        let third = next.turn_runtime.pop_next_queued_turn("t").await.unwrap();
        assert_eq!(third.source_proposed_plan, Some(source));

        // A message whose turn started does not wait, even if its row was not updated in time.
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            let at = now_iso();
            db.upsert_projection_turn(
                "t", "turn-2", Some("m-1"), None, "running", &at, None, None, None, None, None, "[]",
            )
            .unwrap();
        }
        assert_eq!(waiting(), ["m-2", "m-3"]);
        next.turn_runtime.remove_queued_message(&next, "t", "m-2").await;
        assert_eq!(waiting(), ["m-3"]);
        next.turn_runtime.clear_queued_turns(&next, "t").await;
        assert!(waiting().is_empty());
        assert!(!next.turn_runtime.has_queued_turns("t").await);
    }

    #[tokio::test]
    async fn pending_requests_belong_to_their_turn() {
        let state = std::sync::Arc::new(AppState::with_db(None, None));
        let rt = &state.turn_runtime;
        let id = "pending";
        seed_thread(&state, id);
        let flags = || {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            let row = db.get_thread_shell_json(id).unwrap().unwrap();
            (
                row["hasPendingApprovals"] == true,
                row["hasPendingUserInput"] == true,
            )
        };
        rt.register_active_turn(&state, id, "old", oneshot::channel().0, None)
            .await;
        let old = rt
            .register_pending_approval(&state, id, "old", "a", "tool_approval")
            .await
            .unwrap();
        assert_eq!(flags(), (true, false));
        rt.register_active_turn(&state, id, "new", oneshot::channel().0, None)
            .await;
        assert_eq!(old.await.unwrap(), "cancel");
        assert_eq!(flags(), (false, false));
        let (approval, input) = tokio::join!(
            rt.register_pending_approval(&state, id, "new", "b", "tool_approval"),
            rt.register_pending_user_input(&state, id, "new", "c")
        );
        rt.finish_active_turn(&state, id, "old").await;
        assert!(!rt.cancel_matching_turn(&state, id, Some("old")).await);
        assert!(rt
            .register_pending_approval(&state, id, "old", "d", "tool_approval")
            .await
            .is_none());
        assert_eq!(flags(), (true, true));
        let snapshot = || {
            state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .get_thread_json(id)
                .unwrap()
                .unwrap()["pendingInteractions"]
                .clone()
        };
        assert_eq!(snapshot().as_array().unwrap().len(), 2);
        let mut command = json!({"type":"thread.approval.respond","threadId":id,"requestId":"b","commandId":"cmd"});
        assert!(super::dispatch_command(state.clone(), command.clone())
            .await
            .is_err());
        assert_eq!(flags(), (true, true));
        command["decision"] = json!("decline");
        assert!(super::dispatch_command(state.clone(), command.clone())
            .await
            .is_ok());
        command["commandId"] = json!("cmd-2");
        let again = super::dispatch_command(state.clone(), command).await;
        let again = again.unwrap_err().message;
        assert!(again.ends_with("was already answered."), "{again}");
        assert_eq!(snapshot()[0]["status"], "responding");
        assert_eq!(snapshot()[0]["responseCommandId"], "cmd");
        assert_eq!(approval.unwrap().await.unwrap(), "decline");
        assert_eq!(flags(), (false, true));
        assert!(rt.cancel_matching_turn(&state, id, Some("new")).await);
        assert!(input.unwrap().await.is_err());
        assert_eq!(flags(), (false, false));
        assert_eq!(snapshot()[0]["status"], "uncertain");
        rt.register_active_turn(&state, id, "next", oneshot::channel().0, None)
            .await;
        let input = rt
            .register_pending_user_input(&state, id, "next", "e")
            .await
            .unwrap();
        let command = json!({"type":"thread.user-input.respond","threadId":id,"requestId":"e","answers":{"q":"yes","multi":["a","b"]}});
        assert!(super::dispatch_command(state.clone(), command)
            .await
            .is_ok());
        assert_eq!(
            input.await.unwrap(),
            json!({"q":{"answers":["yes"]},"multi":{"answers":["a","b"]}})
        );
        let db = state.db.as_ref().unwrap().lock().unwrap();
        assert!(db
            .record_interaction(id, "next", "userInput", "e", "confirmed", None, None)
            .unwrap());
        db.record_interaction(id, "next", "approval", "f", "pending", None, None)
            .unwrap();
        db.close_interactions(None).unwrap();
        drop(db);
        assert_eq!(snapshot().as_array().unwrap().len(), 1);
        assert_eq!(flags(), (false, false));
    }

    #[test]
    fn empty_shell_detects_missing_project_projection() {
        let state = AppState::with_db(None, None);
        let repair =
            || super::build_snapshot(&state, true).unwrap()["requiresEmptyProjectShellRepair"].clone();
        assert_eq!(repair(), false);
        emit_domain_event(
            &state,
            "project",
            "lost",
            "project.created",
            None,
            json!({}),
        );
        assert_eq!(repair(), true);
        emit_domain_event(
            &state,
            "project",
            "lost",
            "project.deleted",
            None,
            json!({}),
        );
        assert_eq!(repair(), false);
    }

    #[test]
    fn storage_failures_are_not_empty_snapshots_or_successful_replays() {
        let state = AppState::with_db(None, None);
        assert!(super::build_thread_detail_snapshot(&state, "absent").unwrap().is_null());
        state.db.as_ref().unwrap().lock().unwrap().connection()
            .execute_batch("DROP TABLE orchestration_events; DROP TABLE projection_threads;")
            .unwrap();
        assert!(super::build_snapshot(&state, true).is_err());
        assert!(super::build_snapshot(&state, false).is_err());
        assert!(super::build_thread_detail_snapshot(&state, "absent").is_err());
        assert!(super::replay_events(&state, 0, None).is_err());
        assert!(super::replay_events(&state, 0, Some("absent")).is_err());
    }

    #[test]
    fn a_long_snapshot_neither_waits_for_the_shared_database_nor_is_built_for_a_small_gap() {
        let dir = tempfile::tempdir().unwrap();
        let state = std::sync::Arc::new(AppState::with_db(
            None,
            Some(dir.path().join("state.sqlite")),
        ));
        seed_thread(&state, "t-own");
        let mut sequences = Vec::new();
        for _ in 0..130 {
            sequences.push(emit_domain_event(
                &state,
                "thread",
                "t-own",
                "thread.meta-updated",
                None,
                json!({ "threadId": "t-own" }),
            ));
        }
        let last = *sequences.last().unwrap();

        let busy = state.db.as_ref().unwrap().lock().unwrap();
        let (done, wait) = std::sync::mpsc::channel();
        let reader = state.clone();
        std::thread::spawn(move || {
            let snapshot = build_thread_detail_snapshot(&reader, "t-own").unwrap();
            let gap = |thread: &str, cursor: i64| {
                super::thread_gap_after(&reader, thread, cursor).unwrap()
            };
            let _ = done.send((
                snapshot,
                [gap("t-own", last - 3), gap("t-own", last)],
                [gap("t-own", 0), gap("t-own", last + 1), gap("gone", last)],
            ));
        });
        let (snapshot, replayed, refused) = wait
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the snapshot waited for the shared connection");
        drop(busy);
        assert_eq!(snapshot["snapshotSequence"], last);
        let sizes = replayed.map(|gap| gap.map(|(sequence, events)| (sequence, events.len())));
        assert_eq!(sizes, [Some((last, 3)), Some((last, 0))]);
        assert!(
            refused.iter().all(Option::is_none),
            "too long, ahead, and no such thread"
        );
    }

    #[test]
    fn opening_a_chat_copies_nothing_that_was_read() {
        let state = AppState::with_db(None, None);
        seed_thread(&state, "t-big");
        let db = state.db.as_ref().unwrap();
        let payload = json!({ "data": { "rows": vec![json!({ "text": "x" }); 2_000] } }).to_string();
        db.lock()
            .unwrap()
            .insert_thread_activity(
                "a", "t-big", None, "tool", "tool.completed", "Ran", &payload, None,
                "2026-12-31T00:00:00Z",
            )
            .unwrap();
        let (parsed, _) = crate::rpc_ws::allocations::during(|| {
            serde_json::from_str::<Value>(&payload).unwrap()
        });
        let (opened, snapshot) = crate::rpc_ws::allocations::during(|| {
            build_thread_detail_snapshot(&state, "t-big").unwrap()
        });
        assert_eq!(snapshot["thread"]["activities"][0]["payload"].to_string(), payload);
        assert!(opened < parsed + parsed / 2, "{opened} allocations, {parsed} to parse the payload");
    }

    #[test]
    fn thread_detail_snapshot_reports_latest_history_revision() {
        let state = AppState::with_db(None, None);
        seed_thread(&state, "t-rev");
        let snap = build_thread_detail_snapshot(&state, "t-rev").expect("snapshot");
        assert_eq!(snap["historyRevisionSequence"], 0);

        let _ = emit_domain_event(
            &state,
            "thread",
            "t-rev",
            "thread.meta-updated",
            None,
            json!({ "threadId": "t-rev" }),
        );
        let rollback_seq = emit_domain_event(
            &state,
            "thread",
            "t-rev",
            "thread.conversation-rolled-back",
            None,
            json!({ "threadId": "t-rev" }),
        );
        // A rollback on another thread and later ordinary events do not move the fence.
        let _ = emit_domain_event(
            &state,
            "thread",
            "t-other",
            "thread.reverted",
            None,
            json!({ "threadId": "t-other" }),
        );
        let _ = emit_domain_event(
            &state,
            "thread",
            "t-rev",
            "thread.meta-updated",
            None,
            json!({ "threadId": "t-rev" }),
        );
        let snap = build_thread_detail_snapshot(&state, "t-rev").expect("snapshot");
        assert_eq!(snap["historyRevisionSequence"], rollback_seq);
        assert!(snap["snapshotSequence"].as_i64().unwrap() > rollback_seq);

        let revert_seq = emit_domain_event(
            &state,
            "thread",
            "t-rev",
            "thread.reverted",
            None,
            json!({ "threadId": "t-rev" }),
        );
        let snap = build_thread_detail_snapshot(&state, "t-rev").expect("snapshot");
        assert_eq!(snap["historyRevisionSequence"], revert_seq);
    }

    #[test]
    fn replay_events_returns_every_event_past_the_cursor() {
        let state = AppState::with_db(None, None);
        for n in 0..620 {
            let stream = if n % 2 == 0 { "t-a" } else { "t-b" };
            let _ = emit_domain_event(
                &state,
                "thread",
                stream,
                "thread.meta-updated",
                None,
                json!({ "threadId": stream, "n": n }),
            );
        }
        let all = replay_events(&state, 0, None).expect("replay all");
        let all = all.as_array().unwrap();
        assert_eq!(all.len(), 620, "replay must not be truncated to a page");
        let seqs: Vec<i64> = all
            .iter()
            .map(|e| e["sequence"].as_i64().unwrap())
            .collect();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]));

        let after = replay_events(&state, seqs[9], None).expect("replay after cursor");
        assert_eq!(after.as_array().unwrap().len(), 610);
        assert_eq!(after[0]["sequence"], seqs[10]);

        let thread = replay_events(&state, 0, Some("t-a")).expect("replay thread");
        let thread = thread.as_array().unwrap();
        assert_eq!(thread.len(), 310);
        assert!(thread.iter().all(|e| e["aggregateId"] == "t-a"));

        let caught_up = replay_events(&state, *seqs.last().unwrap(), None).expect("caught up");
        assert_eq!(caught_up, json!([]));
    }

    #[test]
    fn turn_completed_activity_matches_ts_projection() {
        let (tone, summary, payload) =
            turn_completed_activity(
                "claudeAgent",
                "completed",
                Some(json!({ "totalCostUsd": 0.0125 })),
                None,
            );
        assert_eq!((tone, summary), ("info", "Turn completed"));
        assert_eq!(
            payload,
            json!({ "state": "completed", "provider": "claudeAgent", "totalCostUsd": 0.0125 })
        );

        let (tone, summary, payload) = turn_completed_activity(
            "codex",
            "error",
            None,
            Some("  codex exited with status 1 "),
        );
        assert_eq!((tone, summary), ("error", "Turn failed"));
        assert_eq!(
            payload,
            json!({ "state": "failed", "errorMessage": "codex exited with status 1" })
        );

        let (tone, summary, payload) =
            turn_completed_activity("claudeAgent", "interrupted", None, Some("ignored"));
        assert_eq!((tone, summary), ("info", "Turn interrupted"));
        assert_eq!(
            payload,
            json!({ "state": "interrupted", "provider": "claudeAgent" })
        );

        assert!(claude_was_cut_off(Some(&json!({ "claudeResultObserved": false }))));
        assert!(!claude_was_cut_off(Some(&json!({ "claudeResultObserved": true }))));
        assert!(!claude_was_cut_off(None));
        let (_, _, payload) = turn_completed_activity("codex", "completed", None, None);
        assert_eq!(payload, json!({ "state": "completed" }));
    }

    #[test]
    fn turn_lifecycle_activities_are_persisted_and_broadcast() {
        let state = AppState::with_db(None, None);
        seed_thread(&state, "t-life");
        let mut rx = state.events.orchestration.subscribe();
        emit_turn_started_activity(&state, "t-life", "turn-1", "codex", Some("  "));
        emit_turn_started_activity(&state, "t-life", "turn-1", "codex", Some("gpt-5.4"));
        emit_turn_completed_activity(
            &state,
            "t-life",
            "turn-1",
            "codex",
            "error",
            None,
            Some("boom"),
        );
        let started = rx.try_recv().expect("turn.started event");
        assert_eq!(started["type"], "thread.activity-appended");
        assert_eq!(started["payload"]["activity"]["kind"], "turn.started");
        assert_eq!(
            started["payload"]["activity"]["payload"],
            json!({ "model": "gpt-5.4", "provider": "codex" })
        );
        let completed = rx.try_recv().expect("turn.completed event");
        assert_eq!(completed["payload"]["activity"]["kind"], "turn.completed");
        assert_eq!(completed["payload"]["activity"]["tone"], "error");
        assert!(
            rx.try_recv().is_err(),
            "a blank model emits no turn.started row"
        );

        let thread = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .get_thread_json("t-life")
            .unwrap()
            .unwrap();
        let kinds: Vec<&str> = thread["activities"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["kind"].as_str())
            .collect();
        assert_eq!(kinds, vec!["turn.started", "turn.completed"]);
    }

    /// The app, tools and checkpoints use the folder inside the worktree; so must the agent.
    #[test]
    fn a_thread_of_a_subfolder_runs_there_in_its_worktree() {
        let state = AppState::with_db(None, None);
        let cwd = |working: Option<&str>| {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            let now = now_iso();
            db.upsert_thread(
                "t-sub", "p-sub", "t", r#"{"provider":"codex","model":"m"}"#, "full-access",
                "default", None, Some("/wt/repo"), "worktree", &now, &now,
            )
            .unwrap();
            db.update_thread_meta_patch(
                "t-sub", None, None, None, None, Some(working), None, None, None, None, None, &now,
            )
            .unwrap();
            drop(db);
            resolve_thread_execution_context(&state, "t-sub", &Value::Null).3.unwrap()
        };
        assert_eq!(cwd(None), "/wt/repo");
        assert_eq!(cwd(Some("/wt/repo/packages/app")), "/wt/repo/packages/app");
        for elsewhere in ["/repo/packages/app", "/wt/repo-2", "/wt/repo/../x"] {
            assert_eq!(cwd(Some(elsewhere)), "/wt/repo");
        }
    }

    #[tokio::test]
    async fn project_create_preserves_disjoint_folders_and_rejects_nested_ones() {
        let state = Arc::new(AppState::with_db(None, None));
        // Projects keep real paths; Windows may shorten the temp folder's.
        let root = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let root = saint_providers::skills_catalog::display_path(root)
            .join(format!("saint-multi-{}", Uuid::new_v4()));
        let extra = root.join("extra");
        std::fs::create_dir_all(&extra).unwrap();
        let err = dispatch_command(
            state.clone(),
            json!({
                "type": "project.create",
                "commandId": "cmd-multi-1",
                "projectId": "p-multi",
                "title": "Multi",
                "workspaceRoot": root.to_string_lossy(),
                "createWorkspaceRootIfMissing": true,
                "additionalFolders": [extra.to_string_lossy()],
                "createdAt": now_iso(),
            }),
        )
        .await
        .expect_err("nested folders must be refused");
        assert!(
            err.message.contains("additional folders"),
            "{}",
            err.message
        );
        assert!(
            state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .get_project_json("p-multi")
                .unwrap()
                .is_none(),
            "a refused command must not create a project"
        );

        let created = dispatch_command(state.clone(), json!({
            "type":"project.create","commandId":"cmd-multi-valid","projectId":"p-multi",
            "title":"Multi","workspaceRoot":root.join("main"),"createWorkspaceRootIfMissing":true,
            "additionalFolders":[extra],"createdAt":now_iso(),
        })).await.unwrap();
        let project = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .get_project_json("p-multi")
            .unwrap()
            .unwrap();
        assert_eq!(project["additionalFolders"], json!([extra]));
        let events =
            replay_events(&state, created["sequence"].as_i64().unwrap() - 1, None).unwrap();
        assert_eq!(
            events[0]["payload"]["additionalFolders"],
            project["additionalFolders"]
        );

        let ok = dispatch_command(
            state.clone(),
            json!({
                "type": "project.create",
                "commandId": "cmd-multi-2",
                "projectId": "p-single",
                "title": "Single",
                "workspaceRoot": extra.to_string_lossy(),
                "additionalFolders": [],
                "createdAt": now_iso(),
            }),
        )
        .await
        .expect("single-folder project");
        let seq = ok["sequence"].as_i64().unwrap();
        let events = replay_events(&state, seq - 1, None).unwrap();
        assert_eq!(events[0]["type"], "project.created");
        assert_eq!(events[0]["payload"]["additionalFolders"], json!([]));
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod claude_context_usage_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// Answers the request with `reply(request_id)` and keeps stdout open afterwards, so a
    /// missing answer waits for the timeout.
    async fn exchange(reply: impl FnOnce(&str) -> String + Send + 'static, timeout_ms: u64) -> Option<Value> {
        let (mut stdin, claude_in) = tokio::io::duplex(4096);
        let (mut claude_out, stdout) = tokio::io::duplex(4096);
        let mut lines = BufReader::new(stdout).lines();
        let claude = tokio::spawn(async move {
            let mut requests = BufReader::new(claude_in).lines();
            let request: Value =
                serde_json::from_str(&requests.next_line().await.unwrap().unwrap()).unwrap();
            let id = request["request_id"].as_str().unwrap().to_string();
            claude_out.write_all(reply(&id).as_bytes()).await.unwrap();
            std::future::pending::<()>().await;
        });
        let snapshot = read_claude_context_usage(
            &mut stdin,
            &mut lines,
            &mut Default::default(),
            std::time::Duration::from_millis(timeout_ms),
        )
        .await;
        claude.abort();
        snapshot
    }

    #[tokio::test]
    async fn matching_success_response_becomes_a_snapshot_and_other_lines_are_skipped() {
        let snapshot = exchange(
            |id| {
                format!(
                    "{}\nnot json\n{}\n{}\n",
                    json!({"type":"stream_event","event":{"type":"message_start"}}),
                    json!({"type":"control_response","response":{"subtype":"success","request_id":"other","response":{"totalTokens":1}}}),
                    json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":{
                        "totalTokens": 20247.4, "maxTokens": 200000, "rawMaxTokens": 200000,
                        "autoCompactThreshold": 167000, "categories": [], "isAutoCompactEnabled": true,
                        "apiUsage": {"input_tokens": 5, "cache_read_input_tokens": 20000, "output_tokens": 30}
                    }}}),
                )
            },
            1_000,
        )
        .await;
        assert_eq!(
            snapshot,
            Some(json!({
                "usedTokens": 20247,
                "lastUsedTokens": 20247,
                "maxTokens": 167000,
                "usedPercent": 20247.0 / 167000.0 * 100.0,
                "rawMaxTokens": 200000,
                "autoCompactThreshold": 167000,
                "inputTokens": 20005,
                "lastInputTokens": 20005,
                "cachedInputTokens": 20000,
                "lastCachedInputTokens": 20000,
                "outputTokens": 30,
                "lastOutputTokens": 30,
                "compactsAutomatically": true,
                "provider": "claudeAgent",
            }))
        );
    }

    #[tokio::test]
    async fn sends_a_summary_context_usage_control_request() {
        let (mut stdin, claude_in) = tokio::io::duplex(4096);
        let (_claude_out, stdout) = tokio::io::duplex(4096);
        let mut lines = BufReader::new(stdout).lines();
        let snapshot = read_claude_context_usage(
            &mut stdin,
            &mut lines,
            &mut Default::default(),
            std::time::Duration::from_millis(50),
        )
        .await;
        assert_eq!(snapshot, None);
        let mut sent = BufReader::new(claude_in).lines();
        let frame: Value = serde_json::from_str(&sent.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(frame["type"], "control_request");
        assert!(frame["request_id"].as_str().unwrap().starts_with("saint-"));
        assert_eq!(
            frame["request"],
            json!({ "subtype": "get_context_usage", "detail": "summary" })
        );
    }

    #[tokio::test]
    async fn error_response_and_silence_return_none_within_the_timeout() {
        let snapshot = exchange(
            |id| format!("{}\n", json!({"type":"control_response","response":{"subtype":"error","request_id":id,"error":"unsupported"}})),
            1_000,
        )
        .await;
        assert_eq!(snapshot, None);
        let started = std::time::Instant::now();
        let snapshot = exchange(|_| String::new(), 100).await;
        assert_eq!(snapshot, None);
        assert!(started.elapsed() < std::time::Duration::from_millis(900));
    }

    #[test]
    fn snapshot_caps_used_tokens_at_the_effective_window() {
        assert_eq!(
            claude_context_usage_snapshot(&json!({ "totalTokens": 300, "maxTokens": 200 })),
            Some(json!({ "usedTokens": 200, "lastUsedTokens": 300, "maxTokens": 200, "usedPercent": 100.0, "provider": "claudeAgent" }))
        );
        assert_eq!(
            claude_context_usage_snapshot(&json!({ "totalTokens": 5, "maxTokens": 0 })),
            Some(json!({ "usedTokens": 5, "lastUsedTokens": 5, "provider": "claudeAgent" }))
        );
        assert_eq!(claude_context_usage_snapshot(&json!({ "maxTokens": 5 })), None);
        let kinds = json!([
            { "name": "Messages", "tokens": 9.6, "kind": "used", "color": "blue" },
            { "name": "Other", "kind": "new", "isDeferred": true, "color": " " },
            { "name": " " },
        ]);
        let usage = json!({
            "totalTokens": 5, "categories": kinds, "agents": [{}], "mcpTools": [],
            "skills": { "totalSkills": 2 }, "memoryFiles": [{}, {}]
        });
        let snapshot = claude_context_usage_snapshot(&usage).unwrap();
        assert_eq!(
            snapshot["contextCategories"],
            json!([
                { "name": "Messages", "tokens": 10, "kind": "used", "color": "blue" },
                { "name": "Other", "tokens": 0, "isDeferred": true },
            ])
        );
        assert_eq!(snapshot["customAgentCount"], 1);
        assert_eq!(snapshot["skillCount"], 2);
        assert_eq!(snapshot["memoryFileCount"], 2);
        assert_eq!(snapshot["mcpToolCount"], Value::Null);
    }
}
