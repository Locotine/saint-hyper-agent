//! `thread.archive` and `thread.unarchive` as the TypeScript decider runs them.
//!
//! Archiving a thread archives its still-active subagent subtree with it; restoring brings
//! back the archived part of that subtree. The commanded thread goes last, so the command
//! receipt records its event. Archive clears a pending Claude cache review and the snooze.

use std::collections::{HashMap, HashSet, VecDeque};

use rusqlite::types::Value as SqlValue;
use serde_json::{json, Value};

use super::thread_metadata::{invariant_error, require_thread};
use super::{emit_domain_event, emit_shell_thread_upserted, record_command_receipt};
use crate::rpc_ws::RpcError;
use crate::AppState;

/// TypeScript `THREAD_NOT_ARCHIVED_INVARIANT_MARKER`.
const THREAD_NOT_ARCHIVED_INVARIANT_MARKER: &str = "is not archived for command";

struct ThreadNode {
    id: String,
    parent: Option<String>,
    archived: bool,
    has_cache_review: bool,
}

fn db_error(e: impl std::fmt::Display) -> RpcError {
    RpcError::new(e.to_string())
}

/// Live threads with their parent, archive state and pending cache review.
fn live_threads(state: &AppState) -> Result<Vec<ThreadNode>, RpcError> {
    let Some(db) = &state.db else {
        return Ok(Vec::new());
    };
    let guard = db
        .lock()
        .map_err(|_| RpcError::new("Saint database is unavailable."))?;
    let mut stmt = guard
        .connection()
        .prepare(
            "SELECT thread_id, parent_thread_id, archived_at IS NOT NULL,
               claude_cache_review_json IS NOT NULL
             FROM projection_threads WHERE deleted_at IS NULL
             ORDER BY created_at ASC, thread_id ASC",
        )
        .map_err(db_error)?;
    let rows = stmt
        .query_map([], |r| {
            Ok(ThreadNode {
                id: r.get(0)?,
                parent: r.get(1)?,
                archived: r.get(2)?,
                has_cache_review: r.get(3)?,
            })
        })
        .map_err(db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_error)?;
    Ok(rows)
}

/// TypeScript `collectSubagentDescendants`: breadth-first, each thread once.
fn subagent_descendants<'a>(threads: &'a [ThreadNode], root: &str) -> Vec<&'a ThreadNode> {
    let mut children: HashMap<&str, Vec<&ThreadNode>> = HashMap::new();
    for thread in threads {
        if let Some(parent) = thread.parent.as_deref() {
            children.entry(parent).or_default().push(thread);
        }
    }
    let mut visited: HashSet<&str> = HashSet::from([root]);
    let mut queue: VecDeque<&str> = VecDeque::from([root]);
    let mut descendants = Vec::new();
    while let Some(parent) = queue.pop_front() {
        for child in children.get(parent).into_iter().flatten() {
            if visited.insert(child.id.as_str()) {
                descendants.push(*child);
                queue.push_back(child.id.as_str());
            }
        }
    }
    descendants
}

fn patch(
    state: &AppState,
    thread_id: &str,
    columns: &[(&str, SqlValue)],
    at: &str,
) -> Result<(), RpcError> {
    if let Some(db) = &state.db {
        db.lock()
            .map_err(|_| RpcError::new("Saint database is unavailable."))?
            .patch_thread_columns(thread_id, columns, Some(at))
            .map_err(db_error)?;
    }
    Ok(())
}

/// The decider's checks and first event for `thread.delete`: the thread must exist and not
/// be deleted, and a pending Claude cache review is cleared before `thread.deleted`.
///
/// TypeScript also refuses while a checkpoint revert is in progress. Rust reverts inside
/// the dispatch call and records no `checkpoint.revert.started` activity, so there is no
/// revert to wait for.
pub(super) fn prepare_delete(
    state: &AppState,
    command_type: &str,
    thread_id: &str,
    command_id: Option<&str>,
    now: &str,
) -> Result<(), RpcError> {
    let thread = require_thread(state, command_type, thread_id, false)?;
    if thread.is_some_and(|t| !t["claudeCacheReview"].is_null()) {
        patch(
            state,
            thread_id,
            &[("claude_cache_review_json", SqlValue::Null)],
            now,
        )?;
        emit_domain_event(
            state,
            "thread",
            thread_id,
            "thread.claude-cache-set",
            command_id,
            json!({ "threadId": thread_id, "review": null, "updatedAt": now }),
        );
    }
    Ok(())
}

/// Handles `thread.archive` (`archived`) and `thread.unarchive`.
pub(super) async fn handle(
    state: &AppState,
    command_type: &str,
    thread_id: &str,
    command_id: Option<&str>,
    now: &str,
    archived: bool,
) -> Result<Value, RpcError> {
    let thread = require_thread(state, command_type, thread_id, archived)?;
    if !archived && thread.as_ref().is_some_and(|t| t["archivedAt"].is_null()) {
        return Err(invariant_error(
            command_type,
            format!(
                "Thread '{thread_id}' {THREAD_NOT_ARCHIVED_INVARIANT_MARKER} '{command_type}'."
            ),
        ));
    }
    let threads = live_threads(state)?;
    let mut targets: Vec<(String, bool)> = subagent_descendants(&threads, thread_id)
        .into_iter()
        .filter(|t| t.archived != archived)
        .map(|t| (t.id.clone(), t.has_cache_review))
        .collect();
    let root_review = threads
        .iter()
        .any(|t| t.id == thread_id && t.has_cache_review);
    targets.push((thread_id.to_string(), root_review));

    let mut sequence = 0;
    for (target, has_cache_review) in &targets {
        if archived {
            super::goals::pause(state, target);
            state.computer.forget_thread(state, target);
            if *has_cache_review {
                patch(
                    state,
                    target,
                    &[("claude_cache_review_json", SqlValue::Null)],
                    now,
                )?;
                emit_domain_event(
                    state,
                    "thread",
                    target,
                    "thread.claude-cache-set",
                    command_id,
                    json!({ "threadId": target, "review": null, "updatedAt": now }),
                );
            }
            patch(
                state,
                target,
                &[
                    ("snoozed_until", SqlValue::Null),
                    ("snooze_reminder_at", SqlValue::Null),
                ],
                now,
            )?;
            if let Some(db) = &state.db {
                db.lock()
                    .map_err(|_| RpcError::new("Saint database is unavailable."))?
                    // The projection keeps the event's time: archive cleanup compares them.
                    .set_thread_archived_at(target, true, now)
                    .map_err(db_error)?;
            }
            state.claude_processes.stop_idle(target);
            sequence = emit_domain_event(
                state,
                "thread",
                target,
                "thread.archived",
                command_id,
                json!({ "threadId": target, "archivedAt": now, "updatedAt": now }),
            );
        } else {
            if let Some(db) = &state.db {
                db.lock()
                    .map_err(|_| RpcError::new("Saint database is unavailable."))?
                    .set_thread_archived_at(target, false, now)
                    .map_err(db_error)?;
            }
            sequence = emit_domain_event(
                state,
                "thread",
                target,
                "thread.unarchived",
                command_id,
                json!({ "threadId": target, "unarchivedAt": now, "updatedAt": now }),
            );
        }
        emit_shell_thread_upserted(state, target, sequence);
    }
    record_command_receipt(state, command_id, "thread", thread_id, sequence);
    if !archived {
        // Sending a message tries again, and reports a worktree that cannot come back.
        for (target, _) in &targets {
            if let Err(err) = crate::managed_worktrees::restore_for_thread(state, target).await {
                tracing::warn!(thread_id = %target, %err, "could not restore the worktree of an unarchived thread");
            }
        }
    }
    if archived {
        for (target, _) in &targets {
            crate::thread_lifecycle::after_thread_archived(state, target, now);
        }
        // Nobody watches an archived thread, so its turn stops too. This comes last: an agent
        // that archives its own thread ends this call with its turn.
        for (target, _) in &targets {
            state.turn_runtime.clear_queued_turns(state, target).await;
            super::cancel_active_turn(state, target).await;
        }
    }
    Ok(json!({ "sequence": sequence }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::OptionalExtension;

    fn node(id: &str, parent: Option<&str>) -> ThreadNode {
        ThreadNode {
            id: id.into(),
            parent: parent.map(Into::into),
            archived: false,
            has_cache_review: false,
        }
    }

    #[test]
    fn descendants_are_breadth_first_and_cycle_safe() {
        let threads = vec![
            node("root", None),
            node("a", Some("root")),
            node("b", Some("root")),
            node("a1", Some("a")),
            node("loop", Some("loop")),
            node("other", None),
        ];
        let ids: Vec<&str> = subagent_descendants(&threads, "root")
            .into_iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(ids, vec!["a", "b", "a1"]);
        assert!(subagent_descendants(&threads, "loop").is_empty());
    }

    #[tokio::test]
    async fn archive_cascades_to_subagents_restore_brings_them_back_and_delete_checks_the_thread() {
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        let now = crate::rpc::features::now_iso();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            for id in ["root", "child", "grandchild", "other"] {
                db.upsert_thread(
                    id,
                    "p-1",
                    id,
                    "{}",
                    "full-access",
                    "default",
                    None,
                    None,
                    "local",
                    &now,
                    &now,
                )
                .unwrap();
            }
            let conn = db.connection();
            conn.execute(
                "UPDATE projection_threads SET parent_thread_id = 'root' WHERE thread_id = 'child'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE projection_threads SET parent_thread_id = 'child',
                   claude_cache_review_json = '{\"status\":\"pending\"}'
                 WHERE thread_id = 'grandchild'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE projection_threads SET snoozed_until = '2099-01-01T00:00:00.000Z'
                 WHERE thread_id = 'root'",
                [],
            )
            .unwrap();
        }
        let run = |kind: &'static str, id: &'static str| {
            let state = state.clone();
            async move {
                crate::rpc::orchestration::dispatch_command(
                    state,
                    json!({"type": kind, "commandId": format!("{kind}-{id}-{}", uuid::Uuid::new_v4()), "threadId": id}),
                )
                .await
            }
        };
        let column = |id: &str, column: &str| -> Option<String> {
            state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .connection()
                .query_row(
                    &format!("SELECT {column} FROM projection_threads WHERE thread_id = ?1"),
                    [id],
                    |r| r.get(0),
                )
                .unwrap()
        };

        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        let turns = state.active_turn_cancels.clone();
        turns.lock().await.insert("child".into(), stop);
        run("thread.archive", "root").await.unwrap();
        assert!(stopped.try_recv().is_ok(), "the running turn stops");
        for id in ["root", "child", "grandchild"] {
            assert!(column(id, "archived_at").is_some(), "{id}");
        }
        assert!(column("other", "archived_at").is_none());
        assert!(column("grandchild", "claude_cache_review_json").is_none());
        assert!(column("root", "snoozed_until").is_none());
        let again = run("thread.archive", "root").await.unwrap_err();
        assert!(again
            .message
            .contains("is already archived and cannot handle command 'thread.archive'"));

        run("thread.unarchive", "root").await.unwrap();
        for id in ["root", "child", "grandchild"] {
            assert!(column(id, "archived_at").is_none(), "{id}");
        }
        let again = run("thread.unarchive", "root").await.unwrap_err();
        assert!(again
            .message
            .contains("Thread 'root' is not archived for command 'thread.unarchive'."));

        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .connection()
            .execute(
                "UPDATE projection_threads SET claude_cache_review_json = '{}'
                 WHERE thread_id = 'other'",
                [],
            )
            .unwrap();
        let review_before_delete = column("other", "claude_cache_review_json");
        assert!(review_before_delete.is_some());
        run("thread.delete", "other").await.unwrap();
        // A manual delete is purged in the background, so the row may already be gone.
        let row = |column: &str| -> Option<Option<String>> {
            state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .connection()
                .query_row(
                    &format!("SELECT {column} FROM projection_threads WHERE thread_id = 'other'"),
                    [],
                    |r| r.get(0),
                )
                .optional()
                .unwrap()
        };
        if let Some(deleted_at) = row("deleted_at") {
            assert!(deleted_at.is_some());
        }
        assert!(row("claude_cache_review_json").flatten().is_none());
        let again = run("thread.delete", "other").await.unwrap_err();
        assert!(
            again
                .message
                .contains("Thread 'other' was deleted and cannot handle command 'thread.delete'.")
                || again
                    .message
                    .contains("Thread 'other' does not exist for command 'thread.delete'.")
        );
        let missing = run("thread.delete", "missing").await.unwrap_err();
        assert!(missing
            .message
            .contains("Thread 'missing' does not exist for command 'thread.delete'."));
        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
