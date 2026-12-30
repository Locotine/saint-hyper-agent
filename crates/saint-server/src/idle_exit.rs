//! Stops a server nobody uses (TypeScript `idleExit.ts`). A server started over SSH sets
//! `SAINT_IDLE_EXIT_MS`; the next connection starts it again.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::AppState;

/// The idle time after which this server stops; `None` when it never does.
fn idle_limit() -> Option<Duration> {
    let limit = std::env::var("SAINT_IDLE_EXIT_MS").ok()?;
    let limit: u64 = limit.trim().parse().ok()?;
    (limit > 0).then(|| Duration::from_millis(limit))
}

/// Work that stopping now would cut off, whether or not a client is connected.
pub(crate) async fn running_work(state: &AppState) -> Option<&'static str> {
    if !state.turn_runtime.active_thread_ids().await.is_empty() {
        return Some("a turn");
    }
    // Also a turn that starts or settles, and a compaction.
    if state.turn_runtime.has_occupied_threads() {
        return Some("a thread at work");
    }
    if !state.turn_runtime.background_thread_ids().is_empty() {
        return Some("a background task");
    }
    if state.terminal.has_active_work() {
        return Some("a terminal");
    }
    if !state.dev_servers.lock().await.is_empty() {
        return Some("a dev server");
    }
    None
}

/// Why the server is still needed.
async fn busy_with(state: &AppState) -> Option<&'static str> {
    if state.active_ws_connections.load(Ordering::SeqCst) > 0 {
        return Some("a client");
    }
    if let Some(work) = running_work(state).await {
        return Some(work);
    }
    let scheduled = state.db.as_ref().map(|db| {
        let db = db.lock().unwrap_or_else(|held| held.into_inner());
        db.list_automations(None)
    });
    match scheduled {
        Some(Ok(automations)) => automations
            .iter()
            .any(|it| it.enabled && it.archived_at.is_none() && it.next_run_at.is_some())
            .then_some("a scheduled automation"),
        // Stopping could drop a run nobody can see.
        Some(Err(error)) => {
            tracing::warn!(%error, "idle exit could not read the automations; staying up");
            Some("an unreadable schedule")
        }
        None => None,
    }
}

/// Returns once the server has had nothing to do for as long as it may.
pub async fn wait(state: AppState) {
    match idle_limit() {
        Some(limit) => wait_for(&state, limit).await,
        None => std::future::pending().await,
    }
}

async fn wait_for(state: &AppState, limit: Duration) {
    let every = (limit / 4).clamp(Duration::from_millis(20), Duration::from_secs(30));
    let mut idle_since = Instant::now();
    loop {
        tokio::time::sleep(every).await;
        if let Some(reason) = busy_with(state).await {
            tracing::debug!(reason, "idle exit: still in use");
            idle_since = Instant::now();
            continue;
        }
        let last_message = state.last_ws_activity_at.lock().map(|at| *at);
        let since = last_message.map_or(idle_since, |at| at.max(idle_since));
        if since.elapsed() >= limit {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_server_with_work_stays_up() {
        let (state, _root) = crate::rpc::features::tests::test_state();
        let state = (*state).clone();
        let limit = Duration::from_millis(100);
        let ends = |state: AppState| async move {
            tokio::time::timeout(Duration::from_secs(1), wait_for(&state, limit))
                .await
                .is_ok()
        };
        assert!(ends(state.clone()).await);

        let (cancel, _cancelled) = tokio::sync::oneshot::channel();
        let turns = &state.turn_runtime;
        turns
            .register_active_turn(&state, "t", "turn", cancel, None)
            .await;
        assert_eq!(busy_with(&state).await, Some("a turn"));
        assert!(!ends(state.clone()).await);
    }
}
