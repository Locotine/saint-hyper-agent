//! Purging deleted threads (TypeScript `profileStatsArchive.ts` and the purge half of
//! `ThreadDeletionReactor.ts`).
//!
//! A manual delete first hides the thread. Once its terminals are closed and its managed
//! worktree is reclaimed, the thread's profile aggregates are snapshotted into the
//! `profile_stats_deleted_*` tables and every row it owns is hard-deleted in one
//! transaction, so deleting frees disk space without shrinking the Profile page. Its
//! checkpoint refs are deleted after the commit. A startup sweep retries threads a crash
//! or an older build left soft-deleted, when a delete event proves a manual delete.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::profile_stats::{aggregate_skill_usage, SkillMessageRow};
use crate::thread_retention::COMMAND_ID_PREFIX as RETENTION_COMMAND_ID_PREFIX;
use crate::AppState;

/// TypeScript `PROVIDER_COMMAND_REACTOR_CONSUMER`.
const PROVIDER_COMMAND_REACTOR_CONSUMER: &str = "provider-command-reactor.v1";
/// TypeScript `PURGE_STARTUP_SWEEP_DELAY_MS`.
const STARTUP_SWEEP_DELAY: Duration = Duration::from_secs(60);
/// TypeScript `PURGE_FENCE_RETRY_ATTEMPTS` and `PURGE_FENCE_RETRY_DELAY_MS`.
const FENCE_RETRY_ATTEMPTS: usize = 20;
const FENCE_RETRY_DELAY: Duration = Duration::from_millis(100);
/// TypeScript `CHECKPOINT_REFS_PREFIX`.
const CHECKPOINT_REFS_PREFIX: &str = "refs/saint/checkpoints";
const THREAD_DELETED_RUN_ERROR: &str =
    "Automation run was interrupted because its thread was deleted.";

fn token(value: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value)
}

/// TypeScript `isManagedCheckpointRefForThread`.
fn is_managed_checkpoint_ref_for_thread(value: &str, thread_id: &str) -> bool {
    let segment_ok = |s: &str, extra: &[u8]| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || extra.contains(&b))
    };
    let parts: Vec<&str> = value.split('/').collect();
    parts.len() == 6
        && parts[0] == "refs"
        && segment_ok(parts[1], b".")
        && parts[2] == "checkpoints"
        && segment_ok(parts[3], b"")
        && matches!(
            parts[4],
            "turn" | "message-start" | "turn-start" | "turn-live" | "revert-rescue"
        )
        && segment_ok(parts[5], b"")
        && parts[3] == token(thread_id)
}

/// TypeScript `readString`: a non-blank string, untrimmed.
fn read_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

/// TypeScript `parseModelSelection`: provider, instance, model and reasoning effort.
fn parse_model_selection(value: &Value) -> Option<[Option<String>; 4]> {
    if !value.is_object() {
        return None;
    }
    let provider = read_string(&value["provider"]);
    let instance_id = read_string(&value["instanceId"]).or_else(|| provider.clone());
    let options = &value["options"];
    let reasoning = match options {
        Value::Array(entries) => ["reasoningEffort", "effort"].iter().find_map(|id| {
            entries
                .iter()
                .find(|entry| entry.is_object() && entry["id"] == *id)
                .and_then(|entry| read_string(&entry["value"]))
        }),
        Value::Object(_) => {
            read_string(&options["reasoningEffort"]).or_else(|| read_string(&options["effort"]))
        }
        _ => None,
    };
    Some([
        provider,
        instance_id,
        read_string(&value["model"]),
        reasoning,
    ])
}

/// TypeScript `aggregateThreadTurnSnapshotRows`: turn counts by the selection each turn
/// started with, falling back to the thread's own selection.
fn aggregate_turn_rows(
    payloads: &[Option<String>],
    thread_selection_json: Option<&str>,
) -> Vec<([Option<String>; 4], i64)> {
    let thread_selection = thread_selection_json
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| parse_model_selection(&v));
    let mut counts: Vec<([Option<String>; 4], i64)> = Vec::new();
    for payload in payloads {
        let event_selection = payload
            .as_deref()
            .and_then(|p| serde_json::from_str::<Value>(p).ok())
            .and_then(|p| parse_model_selection(&p["modelSelection"]));
        let [provider, instance_id, model, reasoning] = event_selection
            .or_else(|| thread_selection.clone())
            .unwrap_or_default();
        let instance_id = instance_id.or_else(|| provider.clone());
        let key = [provider, instance_id, model, reasoning];
        match counts.iter_mut().find(|(k, _)| *k == key) {
            Some(existing) => existing.1 += 1,
            None => counts.push((key, 1)),
        }
    }
    counts
}

/// TypeScript `hasThreadPurgeFence`: unresolved provider delivery evidence keeps the rows.
///
/// TypeScript also waits for thread events its provider command reactor has not consumed.
/// Rust starts provider work inside the command itself and has no such queue; a turn
/// still running for the thread is its equivalent and is checked by the caller.
///
/// Nothing in Rust settles such a delivery by itself, only a person can. After a week the
/// chat they deleted goes, or its data would stay for good.
fn has_durable_purge_fence(conn: &Connection, thread_id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (
           SELECT 1 FROM orchestration_event_deliveries
           WHERE consumer_name = ?1 AND thread_id = ?2
             AND state IN ('inflight', 'retry', 'dead', 'uncertain')
             AND updated_at > strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-7 days')
         ) OR EXISTS (
           SELECT 1 FROM queued_turn_promotions
           WHERE thread_id = ?2 AND state IN ('queued', 'promoting')
         )",
        params![PROVIDER_COMMAND_REACTOR_CONSUMER, thread_id],
        |r| r.get(0),
    )
}

/// The workspace and checkpoint refs to delete once the purge committed (TypeScript
/// `loadThreadCheckpointCleanup`).
struct CheckpointCleanup {
    cwd: Option<String>,
    refs: Vec<String>,
}

fn load_checkpoint_cleanup(
    conn: &Connection,
    thread_id: &str,
) -> rusqlite::Result<Option<CheckpointCleanup>> {
    let thread = conn
        .query_row(
            "SELECT t.env_mode, t.worktree_path, t.working_directory, p.kind, p.workspace_root
             FROM projection_threads t
             LEFT JOIN projection_projects p ON p.project_id = t.project_id
             WHERE t.thread_id = ?1",
            [thread_id],
            |r| {
                Ok((
                    json!({
                        "envMode": r.get::<_, Option<String>>(0)?,
                        "worktreePath": r.get::<_, Option<String>>(1)?,
                        "workingDirectory": r.get::<_, Option<String>>(2)?,
                    }),
                    json!({
                        "kind": r.get::<_, Option<String>>(3)?,
                        "workspaceRoot": r.get::<_, Option<String>>(4)?,
                    }),
                ))
            },
        )
        .optional()?;
    let Some((thread, project)) = thread else {
        return Ok(None);
    };
    let turns: Vec<(Option<String>, Option<String>)> = conn
        .prepare(
            "SELECT turn_id, checkpoint_ref FROM projection_turns
             WHERE thread_id = ?1 AND (turn_id IS NOT NULL OR checkpoint_ref IS NOT NULL)
             ORDER BY row_id ASC",
        )?
        .query_map([thread_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let messages: Vec<String> = conn
        .prepare(
            "SELECT message_id FROM projection_thread_messages
             WHERE thread_id = ?1 AND message_id IS NOT NULL ORDER BY message_id ASC",
        )?
        .query_map([thread_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let cwd = crate::agent_gateway::thread_write_tools::thread_workspace_cwd(&thread, &project);
    let managed = |r: &str| is_managed_checkpoint_ref_for_thread(r, thread_id);
    let has_persisted_ref = turns.iter().any(|(_, r)| {
        r.as_deref()
            .is_some_and(|r| !r.trim().is_empty() && managed(r))
    });
    let mut refs = BTreeSet::new();
    if cwd.is_some() || has_persisted_ref {
        let thread_token = token(thread_id);
        for (turn_id, checkpoint_ref) in &turns {
            if let Some(r) = checkpoint_ref.as_deref().filter(|r| managed(r)) {
                refs.insert(r.to_string());
            }
            if let Some(turn_id) = turn_id.as_deref().filter(|t| !t.trim().is_empty()) {
                refs.insert(format!(
                    "{CHECKPOINT_REFS_PREFIX}/{thread_token}/turn-start/{}",
                    token(turn_id)
                ));
            }
        }
        for message_id in messages.iter().filter(|m| !m.trim().is_empty()) {
            refs.insert(format!(
                "{CHECKPOINT_REFS_PREFIX}/{thread_token}/message-start/{}",
                token(message_id)
            ));
        }
    }
    Ok(Some(CheckpointCleanup {
        cwd,
        refs: refs.into_iter().filter(|r| managed(r)).collect(),
    }))
}

/// TypeScript `snapshotAndPurgeThread`, inside the caller's transaction. Returns false
/// when the thread row is gone or a durable fence keeps it.
fn snapshot_and_purge(conn: &Connection, thread_id: &str, now: &str) -> Result<bool, String> {
    let db = |e: rusqlite::Error| e.to_string();
    let thread = conn
        .query_row(
            "SELECT project_id, model_selection_json, deleted_at FROM projection_threads
             WHERE thread_id = ?1",
            [thread_id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(db)?;
    let Some((project_id, selection_json, deleted_at)) = thread else {
        return Ok(false);
    };
    if has_durable_purge_fence(conn, thread_id).map_err(db)? {
        return Ok(false);
    }
    let deleted_at = deleted_at.unwrap_or_else(|| now.to_string());

    let turn_payloads: Vec<Option<String>> = conn
        .prepare(
            "SELECT e.payload_json
             FROM orchestration_events e
             LEFT JOIN projection_thread_messages m
               ON m.message_id = json_extract(e.payload_json, '$.messageId')
             WHERE e.event_type = 'thread.turn-start-requested'
               AND COALESCE(json_extract(e.payload_json, '$.threadId'), e.stream_id) = ?1
               AND (m.dispatch_origin IS NULL OR m.dispatch_origin = 'user')",
        )
        .map_err(db)?
        .query_map([thread_id], |r| r.get(0))
        .map_err(db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db)?;
    let prompt_rows: Vec<SkillMessageRow> = conn
        .prepare(
            "SELECT text, skills_json, mentions_json
             FROM projection_thread_messages
             WHERE thread_id = ?1 AND role = 'user' AND source = 'native'
               AND (dispatch_origin IS NULL OR dispatch_origin = 'user')
             ORDER BY created_at ASC, message_id ASC",
        )
        .map_err(db)?
        .query_map([thread_id], |r| {
            Ok(SkillMessageRow {
                text: r.get(0)?,
                skills_json: r.get(1)?,
                mentions_json: r.get(2)?,
            })
        })
        .map_err(db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db)?;
    let turn_rows = aggregate_turn_rows(&turn_payloads, selection_json.as_deref());
    let token_rows = token_snapshot(conn, thread_id).map_err(db)?;
    let skill_rows = aggregate_skill_usage(&prompt_rows, &[]);
    let contributes = !prompt_rows.is_empty()
        || turn_rows.iter().any(|(_, count)| *count > 0)
        || !token_rows.is_empty()
        || skill_rows.iter().any(|s| s.run_count > 0);

    // Snapshots are idempotent per thread, so an interrupted purge can run again.
    for table in [
        "profile_stats_deleted_threads",
        "profile_stats_deleted_prompts",
        "profile_stats_deleted_turns",
        "profile_stats_deleted_skills",
        "profile_stats_deleted_tokens",
    ] {
        conn.execute(
            &format!("DELETE FROM {table} WHERE thread_id = ?1"),
            [thread_id],
        )
        .map_err(db)?;
    }
    if contributes {
        conn.execute(
            "INSERT INTO profile_stats_deleted_threads (thread_id, project_id, deleted_at)
             VALUES (?1, ?2, ?3)",
            params![thread_id, project_id, deleted_at],
        )
        .map_err(db)?;
        conn.execute(
            "INSERT INTO profile_stats_deleted_prompts (thread_id, project_id, created_at)
             SELECT thread_id, ?2, created_at FROM projection_thread_messages
             WHERE thread_id = ?1 AND role = 'user' AND source = 'native'
               AND (dispatch_origin IS NULL OR dispatch_origin = 'user')",
            params![thread_id, project_id],
        )
        .map_err(db)?;
        for ([provider, instance_id, model, reasoning], count) in &turn_rows {
            conn.execute(
                "INSERT INTO profile_stats_deleted_turns
                   (thread_id, provider, provider_instance_id, model, reasoning, turn_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![thread_id, provider, instance_id, model, reasoning, count],
            )
            .map_err(db)?;
        }
        for skill in &skill_rows {
            conn.execute(
                "INSERT INTO profile_stats_deleted_skills (thread_id, name, kind, run_count)
                 VALUES (?1, ?2, ?3, ?4)",
                params![thread_id, skill.name, skill.kind, skill.run_count],
            )
            .map_err(db)?;
        }
        for row in &token_rows {
            let version = (row.provider.as_deref() == Some("claudeAgent")).then_some(1);
            conn.execute(
                "INSERT INTO profile_stats_deleted_tokens
                   (thread_id, created_at, provider, provider_instance_id, model, tokens,
                    token_accounting_version)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    thread_id,
                    row.created_at,
                    row.provider,
                    row.instance_id,
                    row.model,
                    row.tokens,
                    version
                ],
            )
            .map_err(db)?;
        }
    }

    // Settled delivery rows are no longer recovery evidence; unresolved ones fenced above.
    conn.execute(
        "DELETE FROM orchestration_event_deliveries
         WHERE consumer_name = ?1 AND thread_id = ?2 AND state = 'succeeded'",
        params![PROVIDER_COMMAND_REACTOR_CONSUMER, thread_id],
    )
    .map_err(db)?;
    conn.execute(
        "DELETE FROM queued_turn_promotions
         WHERE thread_id = ?1 AND state IN ('promoted', 'cancelled')",
        [thread_id],
    )
    .map_err(db)?;
    // External MCP task ownership outlives the projection; terminalize it with the purge.
    conn.execute(
        "UPDATE external_mcp_tasks SET status = 'failed', updated_at = ?2
         WHERE thread_id = ?1 AND status IN ('planned', 'created')",
        params![thread_id, deleted_at],
    )
    .map_err(db)?;
    conn.execute(
        "DELETE FROM agent_gateway_operations
         WHERE caller_thread_id = ?1 AND status IN ('reserved', 'completed', 'failed')",
        [thread_id],
    )
    .map_err(db)?;
    // In-flight gateway operations keep only deterministic ids and worktree ownership
    // evidence until recovery terminalizes them.
    let live_operations: Vec<(String, String)> = conn
        .prepare(
            "SELECT operation_id, plan_json FROM agent_gateway_operations
             WHERE caller_thread_id = ?1 AND status IN ('dispatching', 'compensating')",
        )
        .map_err(db)?
        .query_map([thread_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db)?;
    for (operation_id, plan_json) in live_operations {
        let plan = crate::agent_gateway::create_threads::redact_plan_for_purged_caller(
            &plan_json,
            &operation_id,
        )?;
        conn.execute(
            "UPDATE agent_gateway_operations
             SET plan_json = ?2,
                 caller_thread_id = 'purged-thread:' || operation_id,
                 caller_turn_id = 'purged-turn:' || operation_id,
                 request_id = operation_id,
                 fingerprint = operation_id,
                 result_json = NULL,
                 error_json = NULL,
                 caller_purged_at = ?3,
                 updated_at = ?3
             WHERE operation_id = ?1 AND status IN ('dispatching', 'compensating')",
            params![operation_id, plan, deleted_at],
        )
        .map_err(db)?;
    }
    // Same scope as the snapshot, so no snapshotted event survives the purge. The delete
    // receipts stay as small idempotency tombstones.
    conn.execute(
        "DELETE FROM orchestration_events
         WHERE aggregate_kind = 'thread'
           AND (stream_id = ?1 OR json_extract(payload_json, '$.threadId') = ?1)",
        [thread_id],
    )
    .map_err(db)?;
    for table in [
        "checkpoint_diff_blobs",
        "provider_session_runtime",
        "economy_hibernation",
        "project_import_history",
        "projection_pending_interactions",
        "projection_thread_activities",
        "profile_stats_claude_legacy_usage",
        "projection_thread_messages",
        "message_text_segments",
        "projection_thread_proposed_plans",
        "projection_thread_sessions",
        "projection_turns",
    ] {
        conn.execute(
            &format!("DELETE FROM {table} WHERE thread_id = ?1"),
            [thread_id],
        )
        .map_err(db)?;
    }
    let run_result = json!({
        "outcome": "needs-attention",
        "summary": THREAD_DELETED_RUN_ERROR,
        "severity": "warning",
        "unread": true,
        "archivedAt": null,
    })
    .to_string();
    conn.execute(
        "UPDATE automation_runs
         SET status = 'interrupted', error = ?2, result_json = ?3,
             finished_at = COALESCE(finished_at, ?4), updated_at = ?4,
             lease_expires_at = NULL, claimed_by = NULL
         WHERE thread_id = ?1
           AND status NOT IN ('succeeded', 'failed', 'cancelled', 'interrupted', 'skipped')",
        params![thread_id, THREAD_DELETED_RUN_ERROR, run_result, deleted_at],
    )
    .map_err(db)?;
    conn.execute(
        "DELETE FROM projection_threads WHERE thread_id = ?1",
        [thread_id],
    )
    .map_err(db)?;
    Ok(true)
}

/// The thread's token deltas as the live profile counts them.
fn token_snapshot(
    conn: &Connection,
    thread_id: &str,
) -> rusqlite::Result<Vec<saint_sqlite::token_stats::ThreadTokenSnapshotRow>> {
    saint_sqlite::token_stats::thread_token_snapshot_on(conn, thread_id)
}

/// TypeScript `deleteCheckpointRefsForPurge`: a missing workspace or one that is no longer
/// a Git repository is skipped; turn-live captures interrupted before publication are
/// enumerated and released too.
fn delete_checkpoint_refs(thread_id: &str, cleanup: &CheckpointCleanup) -> Result<(), String> {
    if cleanup.refs.is_empty() {
        return Ok(());
    }
    let Some(cwd) = cleanup.cwd.as_deref() else {
        tracing::warn!(
            thread_id,
            count = cleanup.refs.len(),
            "profile stats archive skipped checkpoint ref cleanup because workspace is unavailable"
        );
        return Ok(());
    };
    let git = |args: &[&str]| {
        let mut command = std::process::Command::new("git");
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
        command.arg("-C").arg(cwd).args(args).output()
    };
    let is_repo = Path::new(cwd).is_dir()
        && git(&["rev-parse", "--git-dir"]).is_ok_and(|o| o.status.success());
    if !is_repo {
        tracing::warn!(
            thread_id,
            cwd,
            "profile stats archive skipped checkpoint ref cleanup because workspace is not a git repository"
        );
        return Ok(());
    }
    let mut refs: BTreeSet<String> = cleanup.refs.iter().cloned().collect();
    let live_prefix = format!("{CHECKPOINT_REFS_PREFIX}/{}/turn-live/", token(thread_id));
    let listed =
        git(&["for-each-ref", "--format=%(refname)", &live_prefix]).map_err(|e| e.to_string())?;
    if !listed.status.success() {
        return Err(String::from_utf8_lossy(&listed.stderr).trim().to_string());
    }
    refs.extend(
        String::from_utf8_lossy(&listed.stdout)
            .lines()
            .map(str::trim)
            .filter(|r| r.starts_with(&live_prefix))
            .map(str::to_string),
    );
    let total = refs.len();
    let failed: Vec<String> = refs
        .into_iter()
        .filter(|r| !git(&["update-ref", "-d", r]).is_ok_and(|o| o.status.success()))
        .collect();
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Failed to delete {} of {total} checkpoint ref(s): {}",
            failed.len(),
            failed.join(", ")
        ))
    }
}

/// TypeScript `purgeThreadWithStatsSnapshot`. Returns false when there is nothing to purge.
pub(crate) async fn purge_thread(state: &AppState, thread_id: &str) -> Result<bool, String> {
    let now = crate::rpc::features::now_iso();
    let cleanup = {
        let db = state.db.as_ref().ok_or("Database unavailable")?;
        let guard = db.lock().map_err(|_| "Database lock poisoned")?;
        let Some(cleanup) =
            load_checkpoint_cleanup(guard.connection(), thread_id).map_err(|e| e.to_string())?
        else {
            return Ok(false);
        };
        let tx = guard
            .connection()
            .unchecked_transaction()
            .map_err(|e| e.to_string())?;
        if !snapshot_and_purge(&tx, thread_id, &now)? {
            return Ok(false);
        }
        tx.commit().map_err(|e| e.to_string())?;
        cleanup
    };
    for scope in crate::thread_lifecycle::terminal_scope_ids(thread_id) {
        // What its terminals printed goes with it.
        if let Err(err) = state.terminal.close_with_options(&scope, None, false, true) {
            tracing::debug!(thread_id, %err, "could not delete the terminal history of a thread");
        }
    }
    let thread = thread_id.to_string();
    let deleted = tokio::task::spawn_blocking(move || delete_checkpoint_refs(&thread, &cleanup))
        .await
        .map_err(|e| e.to_string())?;
    if let Err(err) = deleted {
        tracing::warn!(thread_id, %err, "profile stats archive could not delete checkpoint refs after purge");
    }
    Ok(true)
}

/// TypeScript `waitForThreadPurgeFence`: waits for unresolved delivery evidence and, in
/// Rust, for a turn still running for the thread.
async fn wait_for_purge_fence(state: &AppState, thread_id: &str) -> bool {
    for _ in 0..FENCE_RETRY_ATTEMPTS {
        let durable = state
            .db
            .as_ref()
            .and_then(|db| has_durable_purge_fence(db.lock().ok()?.connection(), thread_id).ok())
            .unwrap_or(true);
        let running = crate::rpc::server_and_provider::running_threads(state)
            .await
            .contains(thread_id);
        if !durable && !running {
            return true;
        }
        tokio::time::sleep(FENCE_RETRY_DELAY).await;
    }
    tracing::warn!(
        thread_id,
        "thread deletion retained unresolved provider delivery evidence"
    );
    false
}

/// TypeScript `cleanupThreadBeforePurge`: the provider work and terminals of the thread.
async fn cleanup_before_purge(state: &AppState, thread_id: &str) {
    state.turn_runtime.clear_queued_turns(state, thread_id).await;
    if let Ok(mut sessions) = state.claude_sessions.lock() {
        sessions.remove(thread_id);
    }
    // Before the worktree goes: the process works in it.
    state.claude_processes.retire_and_wait(thread_id).await;
    crate::rpc::orchestration::cancel_active_turn(state, thread_id).await;
    for scope in crate::thread_lifecycle::terminal_scope_ids(thread_id) {
        if let Err(err) = state.terminal.close(&scope, None) {
            tracing::debug!(thread_id, %err, "thread lifecycle cleanup skipped terminal close");
        }
    }
}

/// TypeScript `processThreadDeleted`: terminals close, the managed worktree is reclaimed
/// while the soft-deleted row still names it, then a manual delete is purged.
pub(crate) fn spawn_after_delete(state: &AppState, thread_id: &str, command_id: Option<&str>) {
    let state = state.clone();
    let thread_id = thread_id.to_string();
    let retention = command_id.is_some_and(|id| id.starts_with(RETENTION_COMMAND_ID_PREFIX));
    tokio::spawn(async move {
        cleanup_before_purge(&state, &thread_id).await;
        if let Err(err) = crate::managed_worktrees::prune_projected(&state).await {
            tracing::warn!(%thread_id, %err, "thread lifecycle cleanup skipped managed worktree prune");
        }
        // Legacy retention deletes only hid the thread.
        if retention || !wait_for_purge_fence(&state, &thread_id).await {
            return;
        }
        if let Err(err) = purge_thread(&state, &thread_id).await {
            // The thread stays soft-deleted; the startup sweep retries it.
            tracing::warn!(%thread_id, %err, "thread deletion cleanup skipped stats archive purge");
        }
    });
}

/// TypeScript `purgeSoftDeletedManualThreads`: soft-deleted threads whose latest delete
/// event proves a manual delete. A thread without one is kept, since purging is final.
pub(crate) async fn purge_soft_deleted_manual_threads(state: &AppState) -> Result<usize, String> {
    let candidates: Vec<String> = {
        let db = state.db.as_ref().ok_or("Database unavailable")?;
        let guard = db.lock().map_err(|_| "Database lock poisoned")?;
        let mut stmt = guard
            .connection()
            .prepare(
                "SELECT t.thread_id FROM projection_threads t
                 WHERE t.deleted_at IS NOT NULL
                   AND (
                     SELECT td.command_id FROM orchestration_events td
                     WHERE td.event_type = 'thread.deleted' AND td.stream_id = t.thread_id
                     ORDER BY td.sequence DESC LIMIT 1
                   ) NOT LIKE ?1",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([format!("{RETENTION_COMMAND_ID_PREFIX}%")], |r| r.get(0))
            .map_err(|e| e.to_string())?
            .collect::<rusqlite::Result<_>>()
            .map_err(|e| e.to_string())?;
        rows
    };
    let mut purged = 0;
    for thread_id in candidates {
        cleanup_before_purge(state, &thread_id).await;
        if !wait_for_purge_fence(state, &thread_id).await {
            continue;
        }
        if let Err(err) = crate::managed_worktrees::prune_projected(state).await {
            tracing::warn!(%thread_id, %err, "thread lifecycle cleanup skipped managed worktree prune");
        }
        match purge_thread(state, &thread_id).await {
            Ok(true) => purged += 1,
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(%thread_id, %err, "profile stats archive failed to purge soft-deleted thread");
            }
        }
    }
    Ok(purged)
}

/// The startup sweep, a minute after the server is up.
pub(crate) fn spawn_startup_sweep(state: &AppState) {
    let state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(STARTUP_SWEEP_DELAY).await;
        match purge_soft_deleted_manual_threads(&state).await {
            Ok(0) => {}
            Ok(count) => {
                tracing::info!(
                    count,
                    "purged soft-deleted threads after stats archive snapshot"
                );
            }
            Err(err) => tracing::warn!(%err, "startup purge sweep for deleted threads failed"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_refs_and_turn_selections_follow_typescript() {
        let t = token("t-1");
        assert!(is_managed_checkpoint_ref_for_thread(
            &format!("refs/saint/checkpoints/{t}/turn/3"),
            "t-1"
        ));
        assert!(!is_managed_checkpoint_ref_for_thread(
            &format!("refs/saint/checkpoints/{t}/other/3"),
            "t-1"
        ));
        assert!(!is_managed_checkpoint_ref_for_thread(
            "refs/saint/checkpoints/a_b_c/12",
            "a/b c"
        ));
        let rows = aggregate_turn_rows(
            &[
                Some(r#"{"modelSelection":{"provider":"claudeAgent","model":"opus","options":[{"id":"effort","value":"low"},{"id":"reasoningEffort","value":"high"}]}}"#.into()),
                Some("{}".into()),
                Some("not json".into()),
            ],
            Some(r#"{"provider":"codex","instanceId":"codex-2","model":"gpt-5","options":{"effort":"medium"}}"#),
        );
        assert_eq!(
            rows,
            vec![
                (
                    [
                        Some("claudeAgent".into()),
                        Some("claudeAgent".into()),
                        Some("opus".into()),
                        Some("high".into())
                    ],
                    1
                ),
                (
                    [
                        Some("codex".into()),
                        Some("codex-2".into()),
                        Some("gpt-5".into()),
                        Some("medium".into())
                    ],
                    2
                ),
            ]
        );
    }

    fn seed(state: &AppState, thread_id: &str, command_id: Option<&str>) {
        let at = "2026-12-20T10:00:00.000Z";
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.upsert_thread(
            thread_id,
            "p-1",
            thread_id,
            r#"{"provider":"codex","model":"gpt-5"}"#,
            "full-access",
            "default",
            None,
            None,
            "local",
            at,
            at,
        )
        .unwrap();
        db.connection()
            .execute_batch(&format!(
                r#"
                INSERT INTO projection_thread_messages (message_id, thread_id, role, text,
                  is_streaming, created_at, updated_at, skills_json)
                  VALUES ('{thread_id}-m', '{thread_id}', 'user', 'use $deploy', 0, '{at}', '{at}',
                    '[{{"name":"review"}}]');
                INSERT INTO projection_thread_activities (activity_id, thread_id, turn_id, tone,
                  kind, summary, payload_json, created_at)
                  VALUES ('{thread_id}-a', '{thread_id}', NULL, 'info', 'note', 's', '{{}}', '{at}');
                INSERT INTO orchestration_events (event_id, aggregate_kind, stream_id,
                  stream_version, event_type, occurred_at, actor_kind, payload_json,
                  metadata_json)
                  VALUES ('{thread_id}-e', 'thread', '{thread_id}', 1,
                    'thread.turn-start-requested', '{at}', 'client',
                    '{{"threadId":"{thread_id}","messageId":"{thread_id}-m"}}', '{{}}');
                UPDATE projection_threads SET deleted_at = '{at}' WHERE thread_id = '{thread_id}';
                "#
            ))
            .unwrap();
        if let Some(command_id) = command_id {
            db.connection()
                .execute(
                    "INSERT INTO orchestration_events (event_id, aggregate_kind, stream_id,
                       stream_version, event_type, occurred_at, command_id, actor_kind,
                       payload_json, metadata_json)
                     VALUES (?1 || '-d', 'thread', ?1, 2, 'thread.deleted', ?2, ?3, 'client',
                       json_object('threadId', ?1), '{}')",
                    params![thread_id, at, command_id],
                )
                .unwrap();
        }
    }

    fn count(state: &AppState, sql: &str, thread_id: &str) -> i64 {
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .connection()
            .query_row(sql, [thread_id], |r| r.get(0))
            .unwrap()
    }

    #[tokio::test]
    async fn the_sweep_purges_manual_deletes_and_keeps_the_profile() {
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        seed(&state, "manual", Some("delete-1"));
        seed(&state, "retained", Some("thread-retention:abc"));
        seed(&state, "unknown", None);
        let profile = |state: &AppState| {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
            let stats = crate::profile_stats::profile_stats(db.connection(), 0, today).unwrap();
            (
                stats["activity"].clone(),
                stats["providerModels"].clone(),
                stats["skills"].clone(),
            )
        };
        let before = profile(&state);

        assert_eq!(purge_soft_deleted_manual_threads(&state).await, Ok(1));

        for table in [
            "projection_threads",
            "projection_thread_messages",
            "projection_thread_activities",
        ] {
            let sql = format!("SELECT COUNT(*) FROM {table} WHERE thread_id = ?1");
            assert_eq!(count(&state, &sql, "manual"), 0, "{table}");
            assert_eq!(count(&state, &sql, "retained"), 1, "{table}");
            assert_eq!(count(&state, &sql, "unknown"), 1, "{table}");
        }
        assert_eq!(
            count(
                &state,
                "SELECT COUNT(*) FROM orchestration_events WHERE stream_id = ?1",
                "manual"
            ),
            0
        );
        assert_eq!(
            count(
                &state,
                "SELECT turn_count FROM profile_stats_deleted_turns WHERE thread_id = ?1",
                "manual"
            ),
            1
        );
        assert_eq!(
            count(
                &state,
                "SELECT COUNT(*) FROM profile_stats_deleted_skills WHERE thread_id = ?1",
                "manual"
            ),
            2
        );
        assert_eq!(profile(&state), before);
        // Purging again finds nothing.
        assert_eq!(purge_thread(&state, "manual").await, Ok(false));
        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn unresolved_deliveries_keep_the_thread() {
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        seed(&state, "fenced", Some("delete-1"));
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .connection()
            .execute(
                "INSERT INTO orchestration_event_deliveries
                   (consumer_name, event_sequence, thread_id, state, updated_at)
                 SELECT ?1, sequence, 'fenced', 'uncertain', 'now' FROM orchestration_events
                 WHERE event_id = 'fenced-e'",
                [PROVIDER_COMMAND_REACTOR_CONSUMER],
            )
            .unwrap();
        assert_eq!(purge_thread(&state, "fenced").await, Ok(false));
        assert_eq!(
            count(
                &state,
                "SELECT COUNT(*) FROM projection_threads WHERE thread_id = ?1",
                "fenced"
            ),
            1
        );
        // A week later nobody will settle it any more.
        let age = |days: i64| {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.connection()
                .execute(
                    "UPDATE orchestration_event_deliveries
                     SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?1)",
                    [format!("-{days} days")],
                )
                .unwrap();
        };
        age(6);
        assert_eq!(purge_thread(&state, "fenced").await, Ok(false));
        age(8);
        assert_eq!(purge_thread(&state, "fenced").await, Ok(true));
        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
