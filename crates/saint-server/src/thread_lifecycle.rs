//! Cleanup after a thread is archived or deleted (TypeScript `ThreadDeletionReactor`).
//!
//! Archive closes the thread's terminals opened at or before the archive, so a terminal a
//! quick restore opened survives; delete closes all of them. Both then run managed-worktree
//! retention. Rust runs this inline after the event instead of from a queued reactor.
//!
//! Not ported yet: detaching a Computer device (W2.6/W6) and the purge of a deleted
//! thread's rows behind a profile-stats snapshot (`profileStatsArchive`).

use std::time::SystemTime;

use crate::AppState;

/// TypeScript `DOCK_TERMINAL_SCOPE_PREFIX`.
const DOCK_TERMINAL_SCOPE_PREFIX: &str = "dock-terminal:";

/// TypeScript `terminalScopeIdsForThread`: the thread's own terminals and its dock terminals.
pub(crate) fn terminal_scope_ids(thread_id: &str) -> [String; 2] {
    [
        thread_id.to_string(),
        format!("{DOCK_TERMINAL_SCOPE_PREFIX}{thread_id}"),
    ]
}

/// TypeScript `closeThreadTerminalScopes` with an archive fence.
pub(crate) fn close_terminals_opened_before(
    state: &AppState,
    thread_id: &str,
    archived_at: &str,
) -> Result<usize, String> {
    let cutoff = chrono::DateTime::parse_from_rfc3339(archived_at)
        .map(SystemTime::from)
        .map_err(|_| format!("Invalid terminal archive fence timestamp: {archived_at}"))?;
    Ok(terminal_scope_ids(thread_id)
        .iter()
        .map(|scope| {
            state
                .terminal
                .close_sessions_opened_at_or_before(scope, cutoff)
        })
        .sum())
}

/// TypeScript `cleanupArchivedThread`, then retention. A stale archive (the thread was
/// restored since) closes nothing. The archive does not wait for it.
pub(crate) fn after_thread_archived(state: &AppState, thread_id: &str, archived_at: &str) {
    let (state, thread_id) = (state.clone(), thread_id.to_string());
    let archived_at = archived_at.to_string();
    tokio::task::spawn_blocking(move || {
        let still_archived = state
            .db
            .as_ref()
            .and_then(|db| db.lock().ok()?.live_thread_archived_at(&thread_id).ok())
            .flatten()
            .is_some();
        if still_archived {
            if let Err(err) = close_terminals_opened_before(&state, &thread_id, &archived_at) {
                tracing::warn!(thread_id, %err, "thread archive cleanup skipped terminal close");
            }
        }
        crate::managed_worktrees::spawn_prune(&state, "thread.archived");
    });
}

/// Closes every terminal of a thread, away from the threads that serve requests.
pub(crate) async fn close_terminals(state: &AppState, thread_id: &str, delete_history: bool) {
    let (terminal, thread_id) = (state.terminal.clone(), thread_id.to_string());
    let closed = tokio::task::spawn_blocking(move || {
        for scope in terminal_scope_ids(&thread_id) {
            if let Err(err) = terminal.close_with_options(&scope, None, false, delete_history) {
                tracing::debug!(thread_id, %err, "thread lifecycle cleanup skipped terminal close");
            }
        }
    });
    if let Err(err) = closed.await {
        tracing::warn!(%err, "closing the terminals of a thread failed");
    }
}

/// TypeScript `processThreadDeleted`: close every terminal, then reclaim the worktree while
/// the soft-deleted row still names it. The delete does not wait for it.
pub(crate) fn after_thread_deleted(state: &AppState, thread_id: &str, command_id: Option<&str>) {
    crate::attachment_cleanup::release(
        state,
        thread_id,
        crate::attachment_cleanup::Release::All,
    );
    crate::thread_purge::spawn_after_delete(state, thread_id, command_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(state: &AppState, scope: &str, terminal: &str) {
        state
            .terminal
            .open(saint_terminal::TerminalOpenOptions {
                thread_id: scope.to_string(),
                terminal_id: terminal.to_string(),
                cwd: std::env::temp_dir().to_string_lossy().to_string(),
                shell: None,
                cols: 80,
                rows: 24,
                env: None,
                initial_command: None,
                stream_output: Some(false),
                sign_in: None,
            })
            .expect("open pty");
    }

    fn open_terminals(state: &AppState) -> Vec<(String, String)> {
        let mut ids: Vec<(String, String)> = state
            .terminal
            .list_snapshots()
            .into_iter()
            .filter(|s| s.thread_id.ends_with("t-life"))
            .map(|s| (s.thread_id, s.terminal_id))
            .collect();
        ids.sort();
        ids
    }

    /// The cleanup runs after the command was answered.
    async fn no_terminals(state: &AppState) {
        for _ in 0..200 {
            if open_terminals(state).is_empty() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("still open: {:?}", open_terminals(state));
    }
    #[tokio::test]
    async fn archive_closes_older_terminals_and_delete_closes_all() {
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        let now = crate::rpc::features::now_iso();
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .upsert_thread(
                "t-life",
                "p-1",
                "Life",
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
        open(&state, "t-life", "main");
        open(&state, "dock-terminal:t-life", "dock");
        std::thread::sleep(std::time::Duration::from_millis(20));
        crate::rpc::orchestration::dispatch_command(
            state.clone(),
            serde_json::json!({"type": "thread.archive", "commandId": "arch-1", "threadId": "t-life"}),
        )
        .await
        .unwrap();
        no_terminals(&state).await;

        // A terminal opened after the archive survives a late archive cleanup.
        std::thread::sleep(std::time::Duration::from_millis(20));
        open(&state, "t-life", "after");
        after_thread_archived(&state, "t-life", &now);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(
            open_terminals(&state),
            vec![("t-life".to_string(), "after".to_string())]
        );

        crate::rpc::orchestration::dispatch_command(
            state.clone(),
            serde_json::json!({"type": "thread.delete", "commandId": "del-1", "threadId": "t-life"}),
        )
        .await
        .unwrap();
        no_terminals(&state).await;
        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
