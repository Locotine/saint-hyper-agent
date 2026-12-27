//! Archives threads nobody used for seven days (TypeScript `threadRetention.ts` and
//! `@saint/shared/threadRetention`).
//!
//! Five minutes after startup and then daily, every live thread whose newest activity is
//! older than the cutoff is archived, unless it is pinned, snoozed, busy, or the thread an
//! enabled automation continues. Only roots whose whole active subtree qualifies are
//! archived (the archive command takes the subtree with it). The pass ends with
//! managed-worktree retention, which also removes the worktrees of archived threads idle for
//! as long, and expires snapshots on days with nothing to archive.
//! Progress goes out as `maintenance` lifecycle events.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::AppState;

/// TypeScript `THREAD_RETENTION_UNUSED_DAYS`.
pub(crate) const UNUSED_DAYS: i64 = 7;
const UNUSED_MS: i64 = UNUSED_DAYS * 24 * 60 * 60 * 1000;
/// TypeScript `THREAD_RETENTION_COMMAND_ID_PREFIX`.
pub(crate) const COMMAND_ID_PREFIX: &str = "thread-retention:";
/// TypeScript `THREAD_RETENTION_INITIAL_SWEEP_DELAY_MS`.
const INITIAL_SWEEP_DELAY: Duration = Duration::from_secs(5 * 60);
/// TypeScript `THREAD_RETENTION_SWEEP_INTERVAL_MS`.
const SWEEP_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// TypeScript `THREAD_RETENTION_BATCH_SIZE`.
const BATCH_SIZE: usize = 25;
/// TypeScript `THREAD_RETENTION_BATCH_PAUSE_MS`.
const BATCH_PAUSE: Duration = Duration::from_millis(50);

fn parse_ms(value: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|at| at.timestamp_millis())
}

/// TypeScript `getThreadLastActivityMs`: the newest of the thread's timestamps, since a
/// forked thread inherits older message times.
fn last_activity_ms(thread: &Value) -> Option<i64> {
    ["latestUserMessageAt", "updatedAt", "createdAt"]
        .iter()
        .filter_map(|key| parse_ms(&thread[*key]))
        .max()
}

/// TypeScript `isRetentionThreadBusy`.
fn is_busy(thread: &Value) -> bool {
    let session = &thread["session"];
    matches!(
        session["status"].as_str(),
        Some("starting" | "running" | "connecting")
    ) || matches!(
        session["orchestrationStatus"].as_str(),
        Some("starting" | "running")
    ) || !session["activeTurnId"].is_null()
        || thread["latestTurn"]["state"] == "running"
        || thread["hasPendingApprovals"] == true
        || thread["hasPendingUserInput"] == true
        || thread["hasLiveTailWork"] == true
}

fn is_set(value: &Value) -> bool {
    !value.is_null()
}

/// TypeScript `isThreadEligibleForRetention`.
fn is_eligible(thread: &Value, cutoff_ms: i64, protected: &HashSet<String>) -> bool {
    let id = thread["id"].as_str().unwrap_or_default();
    !protected.contains(id)
        && thread["isPinned"] != true
        // Archiving clears a pending snooze, so its reminder would never fire.
        && !is_set(&thread["snoozedUntil"])
        && !is_busy(thread)
        && last_activity_ms(thread).is_some_and(|at| at <= cutoff_ms)
}

/// TypeScript `getRetentionArchiveRootIds`: roots whose entire active subtree is eligible.
pub(crate) fn archive_root_ids(
    threads: &[Value],
    now_ms: i64,
    protected: &HashSet<String>,
) -> Vec<String> {
    let cutoff_ms = now_ms - UNUSED_MS;
    let active: Vec<&Value> = threads
        .iter()
        .filter(|t| !is_set(&t["deletedAt"]) && !is_set(&t["archivedAt"]))
        .collect();
    let active_ids: HashSet<&str> = active.iter().filter_map(|t| t["id"].as_str()).collect();
    let mut eligible: HashSet<&str> = HashSet::new();
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for thread in &active {
        let Some(id) = thread["id"].as_str() else {
            continue;
        };
        if is_eligible(thread, cutoff_ms, protected) {
            eligible.insert(id);
        }
        if let Some(parent) = thread["parentThreadId"]
            .as_str()
            .filter(|p| active_ids.contains(p))
        {
            children.entry(parent).or_default().push(id);
        }
    }

    fn can_archive<'a>(
        id: &'a str,
        eligible: &HashSet<&'a str>,
        children: &HashMap<&'a str, Vec<&'a str>>,
        cache: &mut HashMap<&'a str, bool>,
        visiting: &mut HashSet<&'a str>,
    ) -> bool {
        if let Some(cached) = cache.get(id) {
            return *cached;
        }
        if !eligible.contains(id) || visiting.contains(id) {
            return false;
        }
        visiting.insert(id);
        let mut ok = true;
        for child in children.get(id).into_iter().flatten() {
            if !can_archive(child, eligible, children, cache, visiting) {
                ok = false;
                break;
            }
        }
        visiting.remove(id);
        cache.insert(id, ok);
        ok
    }

    let mut cache = HashMap::new();
    let mut visiting = HashSet::new();
    active
        .iter()
        .filter_map(|thread| {
            let id = thread["id"].as_str()?;
            let is_root = thread["parentThreadId"]
                .as_str()
                .map_or(true, |p| !active_ids.contains(p));
            (is_root && can_archive(id, &eligible, &children, &mut cache, &mut visiting))
                .then(|| id.to_string())
        })
        .collect()
}

/// TypeScript `listRetentionProtectedThreadIds`: threads an enabled automation continues.
fn protected_thread_ids(state: &AppState) -> Result<HashSet<String>, String> {
    let db = state.db.as_ref().ok_or("Database unavailable")?;
    let guard = db.lock().map_err(|_| "Database lock poisoned")?;
    Ok(guard
        .list_automations_full(None, false)
        .map_err(|e| e.to_string())?
        .iter()
        .filter(|a| {
            a["enabled"] == true && matches!(a["mode"].as_str(), Some("heartbeat" | "dedicated"))
        })
        .filter_map(|a| a["targetThreadId"].as_str().map(str::to_string))
        .collect())
}

/// TypeScript `publishRetentionMaintenance`.
fn publish(state: &AppState, phase: &str, archived: usize, total: usize) {
    let _ = state.events.lifecycle.send(json!({
        "type": "maintenance",
        "payload": {
            "task": "thread-retention",
            "state": phase,
            "at": crate::rpc::features::now_iso(),
            "deletedCount": archived,
            "totalCount": total,
        },
    }));
}

/// TypeScript `runThreadRetentionSweep`. Returns how many threads were archived.
pub(crate) async fn run_sweep(state: &Arc<AppState>, now_ms: i64) -> Result<usize, String> {
    let threads = {
        let db = state.db.as_ref().ok_or("Database unavailable")?;
        let guard = db.lock().map_err(|_| "Database lock poisoned")?;
        guard.list_threads_shell_json().map_err(|e| e.to_string())?
    };
    let protected = protected_thread_ids(state)?;
    // Rust runs a turn without a lasting session row: a running turn is busy too.
    let running = crate::rpc::server_and_provider::running_threads(state).await;
    let roots: Vec<String> = archive_root_ids(&threads, now_ms, &protected)
        .into_iter()
        .filter(|id| !running.contains(id))
        .collect();
    let total = roots.len();
    let mut archived = 0;
    if total > 0 {
        publish(state, "started", archived, total);
        tracing::info!(count = total, "archiving inactive orchestration threads");
    }
    for batch in roots.chunks(BATCH_SIZE) {
        for thread_id in batch {
            let command = json!({
                "type": "thread.archive",
                "commandId": format!("{COMMAND_ID_PREFIX}{}", uuid::Uuid::new_v4()),
                "threadId": thread_id,
            });
            match crate::rpc::orchestration::dispatch_command(state.clone(), command).await {
                Ok(_) => archived += 1,
                Err(err) => {
                    tracing::warn!(%thread_id, err = %err.message, "failed to archive inactive thread during retention sweep");
                }
            }
        }
        publish(state, "progress", archived, total);
        tokio::time::sleep(BATCH_PAUSE).await;
    }
    // Snapshot expiry must advance even on days with no newly archived threads.
    let idle_cutoff_ms = Some(now_ms - UNUSED_MS);
    if let Err(err) = crate::managed_worktrees::prune_projected_idle(state, idle_cutoff_ms).await {
        tracing::warn!(%err, "managed worktree retention failed after thread retention sweep");
    }
    if total > 0 {
        publish(state, "completed", archived, total);
    }
    Ok(archived)
}

/// TypeScript `startThreadRetentionJob`: once shortly after startup, then daily.
pub(crate) fn spawn_retention_job(state: &AppState) {
    let state = Arc::new(state.clone());
    tokio::spawn(async move {
        tokio::time::sleep(INITIAL_SWEEP_DELAY).await;
        loop {
            let now_ms = chrono::Utc::now().timestamp_millis();
            if let Err(err) = run_sweep(&state, now_ms).await {
                tracing::warn!(%err, "thread retention sweep failed");
            }
            tokio::time::sleep(SWEEP_INTERVAL).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 24 * 60 * 60 * 1000;

    fn at(ms: i64) -> String {
        chrono::DateTime::from_timestamp_millis(ms)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn thread(id: &str, parent: Option<&str>, idle_days: i64, now: i64) -> Value {
        json!({
            "id": id,
            "parentThreadId": parent,
            "createdAt": at(now - idle_days * DAY),
            "updatedAt": at(now - idle_days * DAY),
            "archivedAt": null,
            "deletedAt": null,
            "session": null,
            "latestTurn": null,
        })
    }

    #[test]
    fn roots_qualify_only_with_their_whole_subtree() {
        let now = 1_800_000_000_000;
        let mut pinned = thread("pinned", None, 30, now);
        pinned["isPinned"] = json!(true);
        let mut snoozed = thread("snoozed", None, 30, now);
        snoozed["snoozedUntil"] = json!(at(now + DAY));
        let mut busy = thread("busy", None, 30, now);
        busy["latestTurn"] = json!({"state": "running"});
        let mut forked = thread("forked", None, 30, now);
        // A recent message on an old thread keeps it.
        forked["latestUserMessageAt"] = json!(at(now - DAY));
        let threads = vec![
            thread("old", None, 8, now),
            thread("recent", None, 6, now),
            thread("tree", None, 30, now),
            thread("tree-child", Some("tree"), 30, now),
            thread("held", None, 30, now),
            thread("held-child", Some("held"), 2, now),
            thread("protected", None, 30, now),
            pinned,
            snoozed,
            busy,
            forked,
        ];
        let protected = HashSet::from(["protected".to_string()]);
        assert_eq!(
            archive_root_ids(&threads, now, &protected),
            vec!["old".to_string(), "tree".to_string()]
        );
    }

    #[tokio::test]
    async fn the_sweep_archives_inactive_threads_and_reports_progress() {
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        let now = chrono::Utc::now().timestamp_millis();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            for (id, days) in [("stale", 10), ("fresh", 1)] {
                let stamp = at(now - days * DAY);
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
                    &stamp,
                    &stamp,
                )
                .unwrap();
            }
        }
        let mut lifecycle = state.events.lifecycle.subscribe();
        assert_eq!(run_sweep(&state, now).await, Ok(1));
        let archived = |id: &str| {
            state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .live_thread_archived_at(id)
                .unwrap()
                .is_some()
        };
        assert!(archived("stale") && !archived("fresh"));
        let phases: Vec<String> = std::iter::from_fn(|| lifecycle.try_recv().ok())
            .map(|e| e["payload"]["state"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(phases, vec!["started", "progress", "completed"]);
        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
