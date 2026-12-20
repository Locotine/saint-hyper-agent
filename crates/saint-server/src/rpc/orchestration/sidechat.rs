//! Side-chat lifecycle: the server-internal `thread.sidechat.activity.record` and
//! `thread.sidechat.expire` commands, their `thread.sidechat-activity-recorded` /
//! `thread.sidechat-expired` events and projections, the expired-side-chat execution guard,
//! open-view leases, and the expiry reactor.
//!
//! Port of decider.ts (`validateStandaloneSidechatCreate`, `validateSidechatExecutionAvailable`
//! and the two sidechat command cases), the engine-side expiry-setting check of
//! OrchestrationEngine.ts, ProjectionPipeline.ts, `@saint/shared/sidechatThread`,
//! `@saint/shared/sidechatExpiry`, sidechatLifecycle.ts and Layers/SidechatExpiryReactor.ts.
//!
//! The TypeScript reactor keeps one in-memory timer per side chat. This reactor instead reads
//! the projection on every wake-up (a relevant domain event, a settings change, the next due
//! expiry or a one-minute safety tick) and expires every idle side chat that is due, so it is
//! idempotent and holds no state beyond the open-view leases.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;

use super::thread_metadata::{invariant_error, iso_from_ms, require_thread};
use super::{emit_domain_event, emit_shell_thread_upserted, record_command_receipt};
use crate::{rpc::server_and_provider::load_settings, rpc_ws::RpcError, AppState};

/// `SIDECHAT_EXPIRED_EXECUTION_MESSAGE`.
pub(crate) const SIDECHAT_EXPIRED_EXECUTION_MESSAGE: &str =
    "This side chat expired after a period of inactivity. Start a new side chat.";
/// `SIDECHAT_INACTIVITY_EXPIRY_MS` (the "1h" setting and the fallback).
const SIDECHAT_INACTIVITY_EXPIRY_MS: i64 = 3_600_000;
/// `SIDECHAT_VISIBLE_ACTIVITY_HEARTBEAT_MS`: an open side chat stays active.
const SIDECHAT_VISIBLE_ACTIVITY_HEARTBEAT: Duration = Duration::from_secs(5 * 60);
/// `EXPIRY_RETRY_DELAY_MS`.
const EXPIRY_RETRY_DELAY_MS: i64 = 5_000;
/// Longest the reactor sleeps without re-reading the projection.
const MAX_IDLE: Duration = Duration::from_secs(60);

const ACTIVITY_RECORD: &str = "thread.sidechat.activity.record";
const EXPIRE: &str = "thread.sidechat.expire";

/// `isSidechatThread`: forks a source thread or stands alone with a context.
pub(crate) fn is_sidechat_thread(thread: &Value) -> bool {
    thread["sidechatSourceThreadId"]
        .as_str()
        .is_some_and(|id| !id.is_empty())
        || !thread["sidechatContext"].is_null()
}

pub(crate) fn is_expired_sidechat(thread: &Value) -> bool {
    !thread["sidechatExpiredAt"].is_null()
}

/// `sidechatExpiryMs`: the inactivity window of the `sidechatExpiry` setting, `None` for never.
pub(crate) fn sidechat_expiry_ms(settings: &Value) -> Option<i64> {
    match settings["sidechatExpiry"].as_str() {
        Some("never") => None,
        Some("24h") => Some(24 * SIDECHAT_INACTIVITY_EXPIRY_MS),
        _ => Some(SIDECHAT_INACTIVITY_EXPIRY_MS),
    }
}

fn parse_ms(value: Option<&str>) -> Option<i64> {
    DateTime::parse_from_rfc3339(value?)
        .ok()
        .map(|d| d.timestamp_millis())
}

/// `latestSidechatActivityAt`: the later instant, as an ISO timestamp.
pub(crate) fn latest_sidechat_activity_at(current: Option<&str>, candidate: &str) -> String {
    let Some(candidate_ms) = parse_ms(Some(candidate)) else {
        return current.unwrap_or(candidate).to_string();
    };
    match parse_ms(current) {
        Some(current_ms) => iso_from_ms(current_ms.max(candidate_ms)),
        None => iso_from_ms(candidate_ms),
    }
}

/// `sidechatActivityInstantsEqual`.
pub(crate) fn sidechat_activity_instants_equal(left: &str, right: &str) -> bool {
    match (parse_ms(Some(left)), parse_ms(Some(right))) {
        (Some(l), Some(r)) => l == r,
        _ => left == right,
    }
}

/// The persisted inactivity clock: `sidechatLastActivityAt ?? updatedAt ?? createdAt`.
fn last_activity_at(thread: &Value) -> Option<&str> {
    thread["sidechatLastActivityAt"]
        .as_str()
        .or_else(|| thread["updatedAt"].as_str())
        .or_else(|| thread["createdAt"].as_str())
}

fn thread_has_running_turn(thread: &Value) -> bool {
    thread.pointer("/latestTurn/state").and_then(Value::as_str) == Some("running")
        || matches!(
            thread.pointer("/session/status").and_then(Value::as_str),
            Some("starting" | "running")
        )
}

fn thread_has_pending_interaction(thread: &Value) -> bool {
    thread["hasPendingApprovals"].as_bool() == Some(true)
        || thread["hasPendingUserInput"].as_bool() == Some(true)
}

fn server_command_id(tag: &str) -> String {
    format!("server:{tag}:{}", Uuid::new_v4())
}

/// `validateStandaloneSidechatCreate`: a standalone side chat is a top-level thread in the
/// project's own checkout.
pub(crate) fn validate_standalone_sidechat_create(
    command_type: &str,
    payload: &Value,
) -> Result<(), RpcError> {
    let has_source = ["sourceThreadId", "sourceTurnId", "creationSource"]
        .iter()
        .any(|key| payload.get(*key).is_some())
        || payload.get("parentThreadId").is_some_and(|v| !v.is_null());
    let detail = if has_source {
        Some("A standalone side chat cannot also have a source or parent thread.")
    } else if payload
        .get("envMode")
        .and_then(Value::as_str)
        .unwrap_or("local")
        != "local"
        || payload.get("worktreePath").is_some_and(|v| !v.is_null())
    {
        Some("A standalone side chat runs in the project's local checkout.")
    } else {
        None
    };
    match detail {
        Some(detail) => Err(invariant_error(command_type, detail)),
        None => Ok(()),
    }
}

/// `validateSidechatExecutionAvailable`: an expired side chat runs nothing new.
pub(crate) fn ensure_sidechat_executable(
    state: &AppState,
    command_type: &str,
    thread_id: &str,
) -> Result<(), RpcError> {
    let expired = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.get_thread_shell_json(thread_id).ok()?)
        .is_some_and(|thread| is_expired_sidechat(&thread));
    if expired {
        return Err(invariant_error(
            command_type,
            SIDECHAT_EXPIRED_EXECUTION_MESSAGE,
        ));
    }
    Ok(())
}

fn require_live_sidechat(
    state: &AppState,
    command_type: &str,
    thread_id: &str,
) -> Result<Value, RpcError> {
    let thread = require_thread(state, command_type, thread_id, false)?
        .ok_or_else(|| RpcError::new("Side chats need the Saint database."))?;
    if !is_sidechat_thread(&thread) {
        return Err(invariant_error(
            command_type,
            format!("Thread '{thread_id}' is not a side chat."),
        ));
    }
    if is_expired_sidechat(&thread) {
        return Err(invariant_error(
            command_type,
            format!("Side chat '{thread_id}' already expired."),
        ));
    }
    Ok(thread)
}

/// `thread.sidechat.activity.record`: moves the inactivity clock forward (never back) and
/// emits `thread.sidechat-activity-recorded`.
pub(crate) fn apply_sidechat_activity_record(
    state: &AppState,
    thread_id: &str,
    activity_at: &str,
    command_id: Option<&str>,
) -> Result<Value, RpcError> {
    let thread = require_live_sidechat(state, ACTIVITY_RECORD, thread_id)?;
    let last_activity_at =
        latest_sidechat_activity_at(thread["sidechatLastActivityAt"].as_str(), activity_at);
    if let Some(db) = &state.db {
        db.lock()
            .map_err(|_| RpcError::new("Saint database is unavailable."))?
            .record_thread_sidechat_activity(thread_id, &last_activity_at)
            .map_err(|e| RpcError::new(e.to_string()))?;
    }
    let seq = emit_domain_event(
        state,
        "thread",
        thread_id,
        "thread.sidechat-activity-recorded",
        command_id,
        json!({ "threadId": thread_id, "lastActivityAt": last_activity_at }),
    );
    emit_shell_thread_upserted(state, thread_id, seq);
    record_command_receipt(state, command_id, "thread", thread_id, seq);
    Ok(json!({ "sequence": seq }))
}

/// `thread.sidechat.expire`: expires an idle side chat whose clock still reads
/// `expected_last_activity_at` and that is due under the current `sidechatExpiry` setting,
/// emits `thread.sidechat-expired`, then unloads its provider session.
pub(crate) async fn apply_sidechat_expire(
    state: &Arc<AppState>,
    thread_id: &str,
    expected_last_activity_at: &str,
    expired_at: &str,
    command_id: Option<&str>,
) -> Result<Value, RpcError> {
    let thread = require_live_sidechat(state, EXPIRE, thread_id)?;
    let last_activity_at = last_activity_at(&thread).unwrap_or_default();
    if !sidechat_activity_instants_equal(last_activity_at, expected_last_activity_at) {
        return Err(invariant_error(
            EXPIRE,
            format!("Side chat '{thread_id}' became active before expiry."),
        ));
    }
    if thread_has_running_turn(&thread) || state.turn_runtime.has_active_turn(thread_id).await {
        return Err(invariant_error(
            EXPIRE,
            format!("Side chat '{thread_id}' still has a running turn."),
        ));
    }
    if thread_has_pending_interaction(&thread) {
        return Err(invariant_error(
            EXPIRE,
            format!("Side chat '{thread_id}' still has a pending interaction."),
        ));
    }
    // The engine re-checks the live setting: the window may have changed since the reactor
    // decided to expire.
    let due = sidechat_expiry_ms(&load_settings(state)).is_some_and(|expiry_ms| {
        parse_ms(Some(expected_last_activity_at))
            .is_some_and(|expected| Utc::now().timestamp_millis() >= expected + expiry_ms)
    });
    if !due {
        return Err(invariant_error(
            EXPIRE,
            "Side chat is not due under the current expiry setting.",
        ));
    }
    if let Some(db) = &state.db {
        db.lock()
            .map_err(|_| RpcError::new("Saint database is unavailable."))?
            .mark_thread_sidechat_expired(thread_id, expired_at)
            .map_err(|e| RpcError::new(e.to_string()))?;
    }
    let seq = emit_domain_event(
        state,
        "thread",
        thread_id,
        "thread.sidechat-expired",
        command_id,
        json!({
            "threadId": thread_id,
            "expectedLastActivityAt": expected_last_activity_at,
            "expiredAt": expired_at,
        }),
    );
    emit_shell_thread_upserted(state, thread_id, seq);
    record_command_receipt(state, command_id, "thread", thread_id, seq);
    unload_expired_sidechat_session(state, thread_id).await;
    Ok(json!({ "sequence": seq }))
}

/// The TypeScript reactor stops the provider session of an expired side chat. Rust runs one
/// provider process per turn (and expiry requires no running turn), so unloading drops the
/// queued turns and the cached Claude session id; the projected session row is left as is.
async fn unload_expired_sidechat_session(state: &Arc<AppState>, thread_id: &str) {
    state.turn_runtime.clear_queued_turns(thread_id).await;
    super::cancel_active_turn(state, thread_id).await;
    if let Ok(mut sessions) = state.claude_sessions.lock() {
        sessions.remove(thread_id);
    }
}

// ---------------------------------------------------------------------------
// Open-view leases
// ---------------------------------------------------------------------------

fn viewers() -> &'static Mutex<HashMap<String, usize>> {
    static VIEWERS: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    VIEWERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn viewed_thread_ids() -> HashSet<String> {
    viewers()
        .lock()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default()
}

/// Records activity on `thread_id` when it is a live, unexpired, unarchived side chat.
fn record_view_activity(state: &AppState, thread_id: &str) {
    let is_active_sidechat = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.get_thread_shell_json(thread_id).ok()?)
        .is_some_and(|thread| {
            is_sidechat_thread(&thread)
                && !is_expired_sidechat(&thread)
                && thread["archivedAt"].is_null()
        });
    if !is_active_sidechat {
        return;
    }
    let now = iso_from_ms(Utc::now().timestamp_millis());
    let command_id = server_command_id("sidechat-activity");
    if let Err(err) = apply_sidechat_activity_record(state, thread_id, &now, Some(&command_id)) {
        tracing::warn!(%thread_id, error = %err.message, "failed to persist side chat activity");
    }
}

/// Held while a client streams a thread (`orchestration.subscribeThread`): an open side chat
/// never expires, and opening or closing it counts as activity (TS `viewStarted`/`viewEnded`).
pub(crate) struct SidechatViewLease {
    state: Arc<AppState>,
    thread_id: String,
}

impl SidechatViewLease {
    pub(crate) fn begin(state: Arc<AppState>, thread_id: &str) -> Self {
        if let Ok(mut map) = viewers().lock() {
            *map.entry(thread_id.to_string()).or_default() += 1;
        }
        record_view_activity(&state, thread_id);
        Self {
            state,
            thread_id: thread_id.to_string(),
        }
    }
}

impl Drop for SidechatViewLease {
    fn drop(&mut self) {
        if let Ok(mut map) = viewers().lock() {
            if let Some(count) = map.get_mut(&self.thread_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    map.remove(&self.thread_id);
                }
            }
        }
        record_view_activity(&self.state, &self.thread_id);
    }
}

// ---------------------------------------------------------------------------
// Expiry reactor
// ---------------------------------------------------------------------------

/// Expires every idle side chat that is due now. Returns how long until the next one is due
/// (`None` when nothing is pending or side chats never expire).
pub(crate) async fn sweep_sidechat_expiry(state: &Arc<AppState>) -> Option<Duration> {
    let expiry_ms = sidechat_expiry_ms(&load_settings(state))?;
    let threads: Vec<Value> = {
        let db = state.db.as_ref()?.lock().ok()?;
        let ids = match db.list_active_sidechat_thread_ids() {
            Ok(ids) => ids,
            Err(err) => {
                tracing::warn!(%err, "failed to list side chats for expiry");
                return Some(Duration::from_millis(EXPIRY_RETRY_DELAY_MS as u64));
            }
        };
        ids.iter()
            .filter_map(|id| db.get_thread_shell_json(id).ok().flatten())
            .collect()
    };
    let viewed = viewed_thread_ids();
    let mut next_ms: Option<i64> = None;
    let mut wake_in = |ms: i64| next_ms = Some(next_ms.map_or(ms, |n| n.min(ms)));
    for thread in threads {
        let Some(thread_id) = thread["id"].as_str() else {
            continue;
        };
        // Viewed, running or waiting side chats have no running clock; the event that ends
        // that state wakes the reactor again.
        if viewed.contains(thread_id)
            || thread_has_running_turn(&thread)
            || thread_has_pending_interaction(&thread)
            || state.turn_runtime.has_active_turn(thread_id).await
        {
            continue;
        }
        let now_ms = Utc::now().timestamp_millis();
        let last_ms = parse_ms(last_activity_at(&thread)).unwrap_or(now_ms);
        let remaining = last_ms + expiry_ms - now_ms;
        if remaining > 0 {
            wake_in(remaining);
            continue;
        }
        let command_id = server_command_id("sidechat-expire");
        if let Err(err) = apply_sidechat_expire(
            state,
            thread_id,
            &iso_from_ms(last_ms),
            &iso_from_ms(now_ms),
            Some(&command_id),
        )
        .await
        {
            tracing::warn!(%thread_id, error = %err.message, "failed to expire inactive side chat");
            wake_in(EXPIRY_RETRY_DELAY_MS);
        }
    }
    next_ms.map(|ms| Duration::from_millis(ms.max(0) as u64))
}

/// Handles one domain event; returns whether the reactor should re-read the projection.
fn handle_reactor_event(state: &AppState, event: &Value) -> bool {
    match event["type"].as_str() {
        Some("thread.unarchived") => {
            // A restored side chat gets a fresh inactivity window (TS reactor).
            if let Some(thread_id) = event.pointer("/payload/threadId").and_then(Value::as_str) {
                record_view_activity(state, thread_id);
            }
            true
        }
        Some(
            "thread.created"
            | "thread.sidechat-activity-recorded"
            | "thread.sidechat-expired"
            | "thread.turn-start-requested"
            | "thread.session-set"
            | "thread.archived"
            | "thread.deleted",
        ) => true,
        _ => false,
    }
}

async fn record_viewed_sidechat_activity(state: &AppState) {
    for thread_id in viewed_thread_ids() {
        record_view_activity(state, &thread_id);
    }
}

/// Starts the side-chat expiry reactor. It runs until the event bus closes.
pub fn spawn_sidechat_expiry_reactor(state: AppState) {
    let state = Arc::new(state);
    tokio::spawn(async move {
        let mut events = state.events.orchestration.subscribe();
        let mut settings = state.events.settings.subscribe();
        let mut heartbeat = tokio::time::interval_at(
            tokio::time::Instant::now() + SIDECHAT_VISIBLE_ACTIVITY_HEARTBEAT,
            SIDECHAT_VISIBLE_ACTIVITY_HEARTBEAT,
        );
        loop {
            let wait = sweep_sidechat_expiry(&state)
                .await
                .map_or(MAX_IDLE, |due| due.min(MAX_IDLE));
            let deadline = tokio::time::Instant::now() + wait;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => break,
                    _ = heartbeat.tick() => record_viewed_sidechat_activity(&state).await,
                    event = events.recv() => match event {
                        Ok(event) => {
                            if handle_reactor_event(&state, &event) {
                                break;
                            }
                        }
                        Err(RecvError::Lagged(_)) => break,
                        Err(RecvError::Closed) => return,
                    },
                    change = settings.recv() => match change {
                        Err(RecvError::Closed) => return,
                        _ => break,
                    },
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::orchestration::dispatch_command;

    fn test_state() -> Arc<AppState> {
        let path = std::env::temp_dir().join(format!("saint-sidechat-{}.sqlite", Uuid::new_v4()));
        Arc::new(AppState::with_db(None, Some(path)))
    }

    async fn create_project(state: &Arc<AppState>) -> String {
        let project_id = format!("p-{}", Uuid::new_v4());
        let root = std::env::temp_dir().join(format!("saint-sidechat-root-{}", Uuid::new_v4()));
        dispatch_command(
            state.clone(),
            json!({
                "type": "project.create",
                "commandId": format!("cmd-{}", Uuid::new_v4()),
                "projectId": project_id,
                "title": "Side chats",
                "workspaceRoot": root.to_string_lossy(),
                "createWorkspaceRootIfMissing": true,
                "createdAt": iso_from_ms(Utc::now().timestamp_millis()),
            }),
        )
        .await
        .expect("project");
        project_id
    }

    fn thread(state: &AppState, thread_id: &str) -> Value {
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .get_thread_json(thread_id)
            .unwrap()
            .unwrap()
    }

    fn set_last_activity(state: &AppState, thread_id: &str, at: &str) {
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .record_thread_sidechat_activity(thread_id, at)
            .unwrap();
    }

    async fn create_standalone_sidechat(state: &Arc<AppState>, project_id: &str) -> String {
        let thread_id = format!("t-{}", Uuid::new_v4());
        dispatch_command(
            state.clone(),
            json!({
                "type": "thread.create",
                "commandId": format!("cmd-{}", Uuid::new_v4()),
                "threadId": thread_id,
                "projectId": project_id,
                "title": "About PR 7",
                "branch": null,
                "worktreePath": null,
                "sidechatContext": {
                    "kind": "github-item", "itemKind": "pullRequest",
                    "repository": "o/r", "number": 7, "url": "https://github.com/o/r/pull/7"
                },
                "createdAt": iso_from_ms(Utc::now().timestamp_millis()),
            }),
        )
        .await
        .expect("standalone side chat");
        thread_id
    }

    #[test]
    fn activity_instants_follow_typescript_rules() {
        assert_eq!(
            latest_sidechat_activity_at(
                Some("2026-01-01T00:05:00.000Z"),
                "2026-01-01T00:01:00+00:00"
            ),
            "2026-01-01T00:05:00.000Z"
        );
        assert_eq!(
            latest_sidechat_activity_at(None, "2026-01-01T01:00:00+01:00"),
            "2026-01-01T00:00:00.000Z"
        );
        assert_eq!(latest_sidechat_activity_at(Some("x"), "bad"), "x");
        assert!(sidechat_activity_instants_equal(
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:00.000Z"
        ));
        assert_eq!(
            sidechat_expiry_ms(&json!({ "sidechatExpiry": "never" })),
            None
        );
        assert_eq!(
            sidechat_expiry_ms(&json!({ "sidechatExpiry": "24h" })),
            Some(86_400_000)
        );
        assert_eq!(sidechat_expiry_ms(&json!({})), Some(3_600_000));
    }

    #[tokio::test]
    async fn standalone_sidechat_create_validates_and_starts_its_clock() {
        let state = test_state();
        let project_id = create_project(&state).await;
        let err = dispatch_command(
            state.clone(),
            json!({
                "type": "thread.create", "commandId": format!("cmd-{}", Uuid::new_v4()),
                "threadId": format!("t-{}", Uuid::new_v4()), "projectId": project_id,
                "title": "x", "branch": null, "worktreePath": "/wt",
                "sidechatContext": { "kind": "github-item", "itemKind": "issue",
                                     "repository": "o/r", "number": 1, "url": "u" },
            }),
        )
        .await
        .expect_err("a standalone side chat cannot run in a worktree");
        assert_eq!(
            err.message,
            "Orchestration command invariant failed (thread.create): A standalone side chat runs in the project's local checkout."
        );

        let thread_id = create_standalone_sidechat(&state, &project_id).await;
        let t = thread(&state, &thread_id);
        assert_eq!(t["sidechatContext"]["number"], 7);
        assert_eq!(t["sidechatLastActivityAt"], t["createdAt"]);
        assert!(t["sidechatExpiredAt"].is_null());
    }

    #[tokio::test]
    async fn activity_record_and_expire_follow_the_decider() {
        let state = test_state();
        let project_id = create_project(&state).await;
        let thread_id = create_standalone_sidechat(&state, &project_id).await;

        // Activity never moves the clock backwards.
        apply_sidechat_activity_record(&state, &thread_id, "2000-01-01T00:00:00.000Z", None)
            .unwrap();
        let clock = thread(&state, &thread_id)["sidechatLastActivityAt"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(clock, "2000-01-01T00:00:00.000Z");

        // Not due yet under the default one-hour window.
        let err = apply_sidechat_expire(&state, &thread_id, &clock, &clock, None)
            .await
            .expect_err("not due");
        assert!(err
            .message
            .ends_with("Side chat is not due under the current expiry setting."));
        // A stale expectation means it became active.
        let err =
            apply_sidechat_expire(&state, &thread_id, "2000-01-01T00:00:00.000Z", &clock, None)
                .await
                .expect_err("stale");
        assert_eq!(
            err.message,
            format!("Orchestration command invariant failed (thread.sidechat.expire): Side chat '{thread_id}' became active before expiry.")
        );

        set_last_activity(&state, &thread_id, "2000-01-01T00:00:00.000Z");
        let mut rx = state.events.orchestration.subscribe();
        apply_sidechat_expire(
            &state,
            &thread_id,
            "2000-01-01T00:00:00Z",
            "2000-01-01T02:00:00.000Z",
            Some("cmd-expire-1"),
        )
        .await
        .expect("due side chat expires");
        let event = rx.try_recv().unwrap();
        assert_eq!(event["type"], "thread.sidechat-expired");
        assert_eq!(event["payload"]["expiredAt"], "2000-01-01T02:00:00.000Z");
        assert_eq!(
            thread(&state, &thread_id)["sidechatExpiredAt"],
            "2000-01-01T02:00:00.000Z"
        );

        let err = apply_sidechat_activity_record(&state, &thread_id, &clock, None)
            .expect_err("expired side chats take no activity");
        assert!(err
            .message
            .ends_with(&format!("Side chat '{thread_id}' already expired.")));
        let err = ensure_sidechat_executable(&state, "thread.turn.start", &thread_id)
            .expect_err("expired side chats run nothing");
        assert!(err.message.ends_with(SIDECHAT_EXPIRED_EXECUTION_MESSAGE));

        // Ordinary threads are not side chats.
        let plain = format!("t-{}", Uuid::new_v4());
        dispatch_command(
            state.clone(),
            json!({ "type": "thread.create", "commandId": format!("cmd-{}", Uuid::new_v4()),
                    "threadId": plain, "projectId": project_id, "title": "plain",
                    "branch": null, "worktreePath": null }),
        )
        .await
        .unwrap();
        let err = apply_sidechat_activity_record(&state, &plain, &clock, None).unwrap_err();
        assert!(err
            .message
            .ends_with(&format!("Thread '{plain}' is not a side chat.")));
    }

    #[tokio::test]
    async fn sweep_expires_only_idle_unviewed_due_sidechats() {
        let state = test_state();
        let project_id = create_project(&state).await;
        let due = create_standalone_sidechat(&state, &project_id).await;
        let viewed = create_standalone_sidechat(&state, &project_id).await;
        let fresh = create_standalone_sidechat(&state, &project_id).await;
        set_last_activity(&state, &due, "2000-01-01T00:00:00.000Z");
        set_last_activity(&state, &viewed, "2000-01-01T00:00:00.000Z");

        let lease = SidechatViewLease::begin(state.clone(), &viewed);
        // Opening the view counted as activity.
        assert_ne!(
            thread(&state, &viewed)["sidechatLastActivityAt"],
            "2000-01-01T00:00:00.000Z"
        );
        set_last_activity(&state, &viewed, "2000-01-01T00:00:00.000Z");

        let next = sweep_sidechat_expiry(&state).await;
        assert!(!thread(&state, &due)["sidechatExpiredAt"].is_null());
        assert!(thread(&state, &viewed)["sidechatExpiredAt"].is_null());
        assert!(thread(&state, &fresh)["sidechatExpiredAt"].is_null());
        assert!(next.is_some_and(|d| d <= Duration::from_millis(3_600_000)));

        // A second sweep is a no-op for the expired one (idempotent).
        sweep_sidechat_expiry(&state).await;

        // Closing the view records activity, so it is not immediately due.
        drop(lease);
        sweep_sidechat_expiry(&state).await;
        assert!(thread(&state, &viewed)["sidechatExpiredAt"].is_null());
    }
}
