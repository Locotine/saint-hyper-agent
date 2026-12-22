//! Coordinator wakes: which thread events wake a hub's coordinator, how a burst of events
//! coalesces into one continuation, and how that continuation starts (the heartbeat
//! automation's `automation.runNow`).
//!
//! Ports TypeScript `ProjectAgentReactor` plus `ProjectAgentService.ingestSettledThreadEvent`,
//! `processPendingWakes`, and `dispatchWakeContinuation`:
//!
//! - Settled worker events (`thread.turn-diff-completed`, interrupts, session changes, stops)
//!   and approval / user-input requests land in the durable `project_agent_event_inbox`, keyed
//!   by `<sequence>:<type>` so a replayed event is recorded once.
//! - A wake-eligible row drives `process_pending_wakes`, serialized per hub. It pages the
//!   inbox from the keyset cursor, freezes the eligible range under a busy marker, dispatches
//!   ONE continuation for the whole range, and advances the cursor. Events that arrive while
//!   the coordinator is mid-turn stay queued and go out together in the next continuation.
//! - Receipts make the dispatch exactly-once across crashes: `wake:<hub>:<from>:<to>` holds
//!   the run id, and a sibling `:claim` receipt is written before `runNow`.
//! - Rust automation runs have no deferral (TypeScript `continuationEligibility`), so the
//!   coordinator is also treated as busy while a dispatched run has not reached the thread,
//!   while it waits on user input, and inside the heartbeat's activity cooldown. A 60-second
//!   tick re-drives every enabled hub so deferred events still go out.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use saint_sqlite::repo_project_agent::{ProjectAgentInboxEvent, ProjectAgentWakeCursor};
use saint_sqlite::SqliteStore;
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;

// The worker recovery ladder's own dispatches never settle a worker.
use super::worker_monitor::WORKER_RECOVERY_COMMAND_PREFIX;
use super::{now_iso, publish_event};
use crate::AppState;

/// Events that settle a thread (TypeScript `SETTLE_EVENT_TYPES`).
const SETTLE_EVENT_TYPES: [&str; 4] = [
    "thread.turn-diff-completed",
    "thread.turn-interrupt-requested",
    "thread.session-set",
    "thread.session-stop-requested",
];
/// Thread activities that ask the user for something (TypeScript `REQUEST_ACTIVITY_KINDS`).
const REQUEST_ACTIVITY_KINDS: [&str; 2] = ["approval.requested", "user-input.requested"];

/// Events that wake the coordinator for a managed worker (TypeScript `WORKER_WAKE_EVENT_TYPES`).
const WORKER_WAKE_EVENT_TYPES: [&str; 12] = [
    "thread.turn-diff-completed",
    "worker.completed",
    "thread.turn-interrupt-requested",
    "thread.session-stop-requested",
    "approval.requested",
    "user-input.requested",
    "worker.error",
    "worker.interrupted",
    "worker.stopped",
    "worker.missing",
    "worker.disconnected",
    "worker.needs-you",
];
/// Alerts that wake the coordinator from any hub thread (TypeScript `isWorkerAlertEvent`).
const WORKER_ALERT_EVENT_TYPES: [&str; 12] = [
    "worker.error",
    "worker.interrupted",
    "worker.missing",
    "worker.stopped",
    "worker.disconnected",
    "worker.silent",
    "worker.waiting-overdue",
    "worker.never-started",
    "worker.tool-overtime",
    "worker.needs-you",
    "approval.requested",
    "user-input.requested",
];

const INBOX_PAGE: usize = 50;
/// A dispatch claim younger than this adopts the run it launched (TypeScript `WAKE_CLAIM_TTL_MS`).
const WAKE_CLAIM_TTL: Duration = Duration::from_secs(10 * 60);
/// A busy marker younger than this while the coordinator is mid-turn is live work
/// (TypeScript `COORDINATOR_BUSY_LIVE_MS`).
const COORDINATOR_BUSY_LIVE: Duration = Duration::from_secs(15 * 60);
/// How long a dispatched run may take to reach the coordinator thread before it no
/// longer blocks the next continuation.
const RUN_LAUNCH_WINDOW: Duration = Duration::from_secs(10 * 60);
/// Fallback for `heartbeatCooldownSeconds` (TypeScript `DEFAULT_AUTOMATION_HEARTBEAT_COOLDOWN_SECONDS`).
const DEFAULT_HEARTBEAT_COOLDOWN_SECONDS: i64 = 60;
/// Health tick that re-drives deferred wakes (TypeScript `ProjectAgentService` health timer).
const WAKE_TICK: Duration = Duration::from_secs(60);

const COORDINATOR_CHECKIN_SILENT_SENTINEL: &str = "SILENT";

type ProjectLocks = Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>;
static PROJECT_LOCKS: LazyLock<ProjectLocks> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn project_lock(project_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = PROJECT_LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks
        .entry(project_id.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn with_store<T>(
    state: &AppState,
    f: impl FnOnce(&SqliteStore) -> Result<T, String>,
) -> Result<T, String> {
    let db = state.db.as_ref().ok_or("Database unavailable")?;
    let guard = db
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    f(&guard)
}

fn sql<T>(r: Result<T, saint_sqlite::SqliteStoreError>) -> Result<T, String> {
    r.map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
fn append_activity(
    state: &AppState,
    store: &SqliteStore,
    project_id: &str,
    kind: &str,
    actor_thread_id: Option<&str>,
    goal_id: Option<&str>,
    task_id: Option<&str>,
    summary: &str,
) -> Result<(), String> {
    let activity = sql(store.append_project_agent_activity(
        project_id,
        kind,
        "system",
        actor_thread_id,
        goal_id,
        task_id,
        None,
        summary,
    ))?;
    publish_event(
        state,
        json!({ "type": "activity-appended", "activity": activity }),
    );
    Ok(())
}

fn age_of(iso: &str) -> Option<Duration> {
    let at = DateTime::parse_from_rfc3339(iso).ok()?.with_timezone(&Utc);
    (Utc::now() - at).to_std().ok().or(Some(Duration::ZERO))
}

/// Starts the wake reactor: it subscribes to orchestration events before returning, then
/// reconciles every enabled hub once and re-drives them on a 60-second tick.
pub(crate) fn spawn_wake_reactor(state: Arc<AppState>) {
    if state.db.is_none() {
        return;
    }
    let mut events = state.events.orchestration.subscribe();
    // TypeScript runs the worker health inspection as its own fiber every 60 seconds.
    let health_state = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(super::worker_monitor::WORKER_HEALTH_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            super::worker_monitor::inspect_worker_health(&health_state).await;
        }
    });
    tokio::spawn(async move {
        reconcile_all(&state).await;
        let mut tick = tokio::time::interval(WAKE_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tokio::select! {
                received = events.recv() => match received {
                    Ok(event) => handle_orchestration_event(&state, &event).await,
                    // Missed events are still durable work: re-drive every hub.
                    Err(RecvError::Lagged(_)) => reconcile_all(&state).await,
                    Err(RecvError::Closed) => break,
                },
                _ = tick.tick() => reconcile_all(&state).await,
            }
        }
    });
}

/// Re-drives queued wakes for every enabled hub (startup reconcile and health tick).
pub(crate) async fn reconcile_all(state: &Arc<AppState>) {
    let projects =
        with_store(state, |s| sql(s.list_enabled_project_agent_project_ids())).unwrap_or_default();
    for project_id in projects {
        if let Err(err) = process_pending_wakes(state, &project_id).await {
            tracing::warn!(%project_id, %err, "project coordinator wake failed");
        }
    }
}

/// Re-drives one hub's queued wakes without failing the caller (resume, unarchive).
pub(crate) fn spawn_process_pending_wakes(state: &AppState, project_id: &str) {
    let state = Arc::new(state.clone());
    let project_id = project_id.to_string();
    tokio::spawn(async move {
        if let Err(err) = process_pending_wakes(&state, &project_id).await {
            tracing::warn!(%project_id, %err, "project coordinator wake failed");
        }
    });
}

/// Maps one orchestration event envelope to an inbox event (TypeScript `ProjectAgentReactor`).
pub(crate) async fn handle_orchestration_event(state: &Arc<AppState>, event: &Value) {
    let Some(event_type) = event["type"].as_str() else {
        return;
    };
    super::worker_monitor::track_runtime_activity(state, event);
    let sequence = event["sequence"].as_i64().unwrap_or_default();
    let payload = &event["payload"];
    let Some(thread_id) = payload["threadId"].as_str() else {
        return;
    };
    // Turn ownership (TypeScript `TURN_REQUEST_EVENT_TYPES`); a queued turn keeps the running
    // turn's ownership until its promotion emits `thread.turn-start-requested`.
    if event_type == "thread.turn-start-requested" {
        super::worker_monitor::record_worker_turn_request(
            state,
            thread_id,
            event["commandId"].as_str(),
            payload["dispatchOrigin"].as_str(),
            &now_iso(),
        );
        return;
    }
    let input = if event_type == "thread.activity-appended" {
        let Some(kind) = payload
            .pointer("/activity/kind")
            .and_then(Value::as_str)
            .filter(|k| REQUEST_ACTIVITY_KINDS.contains(k))
        else {
            return;
        };
        SettledEvent {
            thread_id,
            source_event_id: format!("{sequence}:{kind}"),
            event_type: kind,
            checkpoint_status: None,
            turn_id: None,
        }
    } else if SETTLE_EVENT_TYPES.contains(&event_type) {
        if event["commandId"]
            .as_str()
            .is_some_and(|c| c.starts_with(WORKER_RECOVERY_COMMAND_PREFIX))
        {
            return;
        }
        SettledEvent {
            thread_id,
            source_event_id: format!("{sequence}:{event_type}"),
            event_type,
            checkpoint_status: payload["status"].as_str(),
            turn_id: payload["turnId"].as_str(),
        }
    } else {
        return;
    };
    if let Err(err) = ingest_and_follow(state, &input).await {
        tracing::warn!(%thread_id, %err, "failed to record hub thread event");
    }
}

/// Records one hub thread event, then its settlement report, monitor rows and wake.
async fn ingest_and_follow(state: &Arc<AppState>, input: &SettledEvent<'_>) -> Result<(), String> {
    let Some(ingested) = ingest_settled_thread_event(state, input)? else {
        return Ok(());
    };
    let mut rewritten = false;
    if let Some(tracked) = &ingested.tracked {
        rewritten = super::worker_monitor::record_tracked_event(state, tracked).await;
    }
    // Hub state changed: a new inbox row, a rewritten report, or a coordinator turn.
    if ingested.inserted || rewritten || ingested.coordinator {
        super::schedule_digest(state, &ingested.project_id);
    }
    if ingested.wake {
        let project_id = ingested.project_id;
        if let Err(err) = process_pending_wakes(state, &project_id).await {
            tracing::warn!(%project_id, %err, "project coordinator wake failed");
        }
    }
    Ok(())
}

/// A health-loop finding (`worker.missing`, `worker.silent`, …) recorded like any other
/// settled thread event.
pub(super) async fn ingest_health_event(
    state: &Arc<AppState>,
    thread_id: &str,
    source_event_id: String,
    event_type: &str,
) -> Result<(), String> {
    ingest_and_follow(
        state,
        &SettledEvent {
            thread_id,
            source_event_id,
            event_type,
            checkpoint_status: None,
            turn_id: None,
        },
    )
    .await
}

/// What one recorded hub thread event still needs once the store is released.
struct Ingested {
    project_id: String,
    /// A new inbox row was recorded.
    inserted: bool,
    /// The event came from the hub's coordinator (nothing else to follow up).
    coordinator: bool,
    /// A new wake-eligible inbox row was recorded.
    wake: bool,
    /// The event belongs to a tracked worker: settlement report and monitor rows.
    tracked: Option<super::worker_monitor::TrackedEvent>,
}

struct SettledEvent<'a> {
    thread_id: &'a str,
    source_event_id: String,
    event_type: &'a str,
    checkpoint_status: Option<&'a str>,
    turn_id: Option<&'a str>,
}

/// Records a settled hub thread event (TypeScript `ingestSettledThreadEvent`). `None` when
/// the event belongs to no enabled hub or to its coordinator.
fn ingest_settled_thread_event(
    state: &AppState,
    input: &SettledEvent<'_>,
) -> Result<Option<Ingested>, String> {
    with_store(state, |store| {
        let Some(route) = sql(store.resolve_project_agent_wake_route(input.thread_id))? else {
            return Ok(None);
        };
        let Some(config) = sql(store.get_project_agent_config_row(&route.project_id))? else {
            return Ok(None);
        };
        if !config.enabled {
            return Ok(None);
        }
        // A diff that closed missing/error belongs to a turn that did not finish cleanly.
        let event_type = if input.event_type == "thread.turn-diff-completed"
            && input.checkpoint_status.is_some_and(|s| s != "ready")
        {
            "worker.interrupted"
        } else {
            input.event_type
        };
        if route.coordinator {
            // Coordinator self-events never wake coordination; check-in turns record what
            // they concluded instead.
            let mut kind = "wake-skipped";
            let mut summary = "Coordinator self-events do not wake coordination.".to_string();
            let checkin_turn = input
                .turn_id
                .filter(|_| input.event_type == "thread.turn-diff-completed");
            if let Some(turn_id) = checkin_turn {
                let messages = sql(store.list_thread_messages_json(input.thread_id))?;
                let asked = sql(store.turn_pending_message_id(input.thread_id, turn_id))?.flatten();
                if let Some((silent, reply)) =
                    coordinator_checkin_turn_report(&messages, turn_id, asked.as_deref())
                {
                    kind = "coordinator-checkin";
                    summary = match reply {
                        Some(text) if !silent => {
                            let trimmed: String = text.trim().chars().take(500).collect();
                            format!("Coordinator check-in: {trimmed}")
                        }
                        _ => "Coordinator check-in: nothing to report.".to_string(),
                    };
                }
            }
            append_activity(
                state,
                store,
                &route.project_id,
                kind,
                Some(input.thread_id),
                None,
                None,
                &summary,
            )?;
            // Coordinator turns still change what the digest should say.
            return Ok(Some(Ingested {
                project_id: route.project_id,
                inserted: false,
                coordinator: true,
                wake: false,
                tracked: None,
            }));
        }
        let eligible = if route.managed_worker {
            WORKER_WAKE_EVENT_TYPES.contains(&event_type)
        } else {
            WORKER_ALERT_EVENT_TYPES.contains(&event_type)
        };
        let created_at = now_iso();
        let inserted = sql(store.insert_project_agent_inbox_event(
            &route.project_id,
            input.thread_id,
            &input.source_event_id,
            event_type,
            route.task_id.as_deref(),
            eligible,
            &created_at,
        ))?;
        // Paused and archived hubs still record state; only coordinator rows are suppressed.
        let tracked = route
            .managed_worker
            .then(|| super::worker_monitor::TrackedEvent {
                project_id: route.project_id.clone(),
                thread_id: input.thread_id.to_string(),
                source_event_id: input.source_event_id.clone(),
                event_type: event_type.to_string(),
                task_id: route.task_id.clone(),
                inserted,
                coordinator_thread_id: config.coordinator_thread_id.clone(),
                suppress_rows: config.paused_at.is_some() || config.archived_at.is_some(),
                created_at,
            });
        Ok(Some(Ingested {
            project_id: route.project_id,
            inserted,
            coordinator: false,
            wake: inserted && eligible,
            tracked,
        }))
    })
}

fn is_silent_coordinator_checkin_reply(text: &str) -> bool {
    let normalized = text
        .trim()
        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '.' | '!' | '…'))
        .to_uppercase();
    normalized.is_empty() || normalized == COORDINATOR_CHECKIN_SILENT_SENTINEL
}

/// `(silent, reply)` for an automation check-in turn, `None` for any other turn
/// (shared `coordinatorCheckinTurnReport`).
fn coordinator_checkin_turn_report(
    messages: &[Value],
    turn_id: &str,
    asked: Option<&str>,
) -> Option<(bool, Option<String>)> {
    let user_index = messages.iter().position(|m| {
        // Messages from before turns were linked by message carry the turn's id.
        let starts_turn = m["turnId"] == turn_id || asked.is_some_and(|id| m["id"] == id);
        m["role"] == "user" && m["dispatchOrigin"] == "automation" && starts_turn
    })?;
    let reply = messages
        .iter()
        .find(|m| m["role"] == "assistant" && m["turnId"] == turn_id)
        .or_else(|| {
            messages
                .iter()
                .skip(user_index + 1)
                .find(|m| m["role"] == "assistant")
        })
        .map(|m| m["text"].as_str().unwrap_or_default().to_string());
    let silent = reply
        .as_deref()
        .map_or(true, is_silent_coordinator_checkin_reply);
    Some((silent, reply))
}

/// Why a scheduled run of an automation cannot go on in `thread_id` now: something is under
/// way there, or the user used it a moment ago.
pub(crate) fn continuation_deferral(
    store: &SqliteStore,
    automation_id: &str,
    thread_id: &str,
) -> Result<Option<&'static str>, String> {
    if let Some(reason) = sql(store.automation_thread_claim(thread_id))? {
        return Ok(Some(reason));
    }
    if coordinator_mid_turn(store, thread_id)? {
        return Ok(Some("Target thread has an active turn."));
    }
    heartbeat_deferral(store, automation_id, thread_id)
}

/// The coordinator is mid-turn or waiting on an approval (TypeScript wake busy check).
fn coordinator_mid_turn(store: &SqliteStore, thread_id: &str) -> Result<bool, String> {
    let Some(thread) = sql(store.get_thread_json(thread_id))? else {
        return Ok(false);
    };
    let running = sql(store.get_latest_turn_json(thread_id))?
        .is_some_and(|t| t["state"].as_str() == Some("running"));
    Ok(running || thread["hasPendingApprovals"].as_bool() == Some(true))
}

/// Why a heartbeat run cannot start on the coordinator now (TypeScript
/// `AutomationService.continuationEligibility`, plus the not-yet-landed run that Rust's
/// immediate `runNow` dispatch needs to account for).
fn heartbeat_deferral(
    store: &SqliteStore,
    automation_id: &str,
    thread_id: &str,
) -> Result<Option<&'static str>, String> {
    if let Some(thread) = sql(store.get_thread_json(thread_id))? {
        let session_running = matches!(
            thread.pointer("/session/status").and_then(Value::as_str),
            Some("running" | "starting")
        );
        if session_running {
            return Ok(Some("Target thread has an active turn."));
        }
        if thread["hasPendingUserInput"].as_bool() == Some(true) {
            return Ok(Some("Target thread has a pending user-input request."));
        }
    }
    let launching = sql(store.latest_automation_run_launch(automation_id))?.is_some_and(
        |(_, created_at, turn_started)| {
            !turn_started && age_of(&created_at).is_some_and(|age| age < RUN_LAUNCH_WINDOW)
        },
    );
    if launching {
        return Ok(Some(
            "The previous coordinator continuation is still starting.",
        ));
    }
    let cooldown = sql(store.get_automation_json(automation_id))?
        .and_then(|def| def["heartbeatCooldownSeconds"].as_i64())
        .unwrap_or(DEFAULT_HEARTBEAT_COOLDOWN_SECONDS);
    if cooldown <= 0 {
        return Ok(None);
    }
    // The cooldown protects user/agent activity; the automation's own run never throttles
    // its successor.
    let cooling = sql(store.latest_completed_turn_origin(thread_id))?.is_some_and(
        |(completed_at, own_run)| {
            !own_run
                && age_of(&completed_at)
                    .is_some_and(|age| age < Duration::from_secs(cooldown.unsigned_abs()))
        },
    );
    Ok(cooling.then_some("Target thread is inside its activity cooldown."))
}

fn wake_receipt_id(project_id: &str, from: &str, to: &str) -> String {
    format!("wake:{project_id}:{from}:{to}")
}

fn read_wake_run_id(
    store: &SqliteStore,
    project_id: &str,
    receipt_id: &str,
) -> Result<Option<String>, String> {
    Ok(
        sql(store.get_project_agent_receipt_with_time(receipt_id, project_id))?
            .and_then(|(result, _)| result["runId"].as_str().map(ToString::to_string)),
    )
}

fn clear_wake_cursor(
    store: &SqliteStore,
    project_id: &str,
    cursor: &ProjectAgentWakeCursor,
) -> Result<(), String> {
    sql(store.save_project_agent_wake_cursor(
        project_id,
        &ProjectAgentWakeCursor {
            processed_through_inbox_id: cursor.processed_through_inbox_id.clone(),
            processed_through_created_at: cursor.processed_through_created_at.clone(),
            ..ProjectAgentWakeCursor::default()
        },
    ))
}

struct WakeDispatch {
    run_id: Option<String>,
    dispatched: bool,
}

/// Dispatches the coordinator continuation for an inbox range exactly once (TypeScript
/// `dispatchWakeContinuation`).
async fn dispatch_wake_continuation(
    state: &Arc<AppState>,
    project_id: &str,
    receipt_id: &str,
    automation_id: &str,
) -> Result<WakeDispatch, String> {
    let claim_id = format!("{receipt_id}:claim");
    let adopted = with_store(state, |store| {
        if let Some(run_id) = read_wake_run_id(store, project_id, receipt_id)? {
            return Ok(Some(Some(run_id)));
        }
        let young_claim = sql(store.get_project_agent_receipt_with_time(&claim_id, project_id))?
            .is_some_and(|(_, claimed_at)| {
                age_of(&claimed_at).is_some_and(|age| age < WAKE_CLAIM_TTL)
            });
        if young_claim {
            // The earlier dispatch claimed this range: adopt the run it launched.
            let Some((run_id, _, _)) = sql(store.latest_automation_run_launch(automation_id))?
            else {
                return Ok(Some(None));
            };
            sql(store.put_project_agent_receipt(
                receipt_id,
                project_id,
                "wake",
                &json!({ "runId": run_id }),
            ))?;
            return Ok(Some(Some(run_id)));
        }
        sql(store.put_project_agent_receipt(
            &claim_id,
            project_id,
            "wake-claim",
            &json!({ "claimedAt": now_iso() }),
        ))?;
        Ok(None)
    })?;
    if let Some(run_id) = adopted {
        return Ok(WakeDispatch {
            run_id,
            dispatched: false,
        });
    }
    let run = crate::rpc::features::run_automation_now(state, automation_id).map_err(|err| {
        format!(
            "Failed to dispatch coordinator continuation: {}",
            err.message
        )
    })?;
    let run_id = run
        .pointer("/run/id")
        .and_then(Value::as_str)
        .ok_or("automation.runNow returned no run id")?
        .to_string();
    with_store(state, |store| {
        sql(store.put_project_agent_receipt(
            receipt_id,
            project_id,
            "wake",
            &json!({ "runId": run_id }),
        ))
    })?;
    Ok(WakeDispatch {
        run_id: Some(run_id),
        dispatched: true,
    })
}

fn count_goal_continuation(
    state: &AppState,
    project_id: &str,
    goal: Option<&Value>,
) -> Result<(), String> {
    let Some(goal) = goal else {
        return Ok(());
    };
    let goal_id = goal["id"].as_str().unwrap_or_default();
    let revision = goal["revision"].as_i64().unwrap_or_default();
    with_store(state, |store| {
        if sql(store.increment_project_agent_goal_continuation(project_id, goal_id, revision))? {
            if let Some(updated) = sql(store.get_project_agent_goal(project_id, goal_id))? {
                publish_event(state, json!({ "type": "goal-upserted", "goal": updated }));
            }
        }
        Ok(())
    })
}

enum Plan {
    Done,
    Recover {
        from: String,
        to: String,
        automation_id: String,
        coordinator: String,
        active_goal: Option<Value>,
        run_id: Option<String>,
        cursor: ProjectAgentWakeCursor,
    },
    Dispatch {
        eligible: Vec<ProjectAgentInboxEvent>,
        automation_id: String,
        coordinator: String,
        active_goal: Option<Value>,
        scan: (Option<String>, Option<String>),
    },
}

/// Delivers queued coordinator wakes for one hub (TypeScript `processPendingWakes`).
pub(crate) async fn process_pending_wakes(
    state: &Arc<AppState>,
    project_id: &str,
) -> Result<(), String> {
    let lock = project_lock(project_id);
    let _serialized = lock.lock().await;
    let plan = with_store(state, |store| plan_wake(state, store, project_id))?;
    match plan {
        Plan::Done => Ok(()),
        Plan::Recover {
            from,
            to,
            automation_id,
            coordinator,
            active_goal,
            run_id,
            cursor,
        } => {
            let run_id = match run_id {
                Some(run_id) => run_id,
                None => {
                    let receipt_id = wake_receipt_id(project_id, &from, &to);
                    let dispatch =
                        dispatch_wake_continuation(state, project_id, &receipt_id, &automation_id)
                            .await?;
                    let Some(run_id) = dispatch.run_id else {
                        return Ok(());
                    };
                    if dispatch.dispatched {
                        count_goal_continuation(state, project_id, active_goal.as_ref())?;
                    }
                    run_id
                }
            };
            let recorded = with_store(state, |store| {
                let to_row = sql(store.get_project_agent_inbox_event(project_id, &to))?;
                sql(store.save_project_agent_wake_cursor(
                    project_id,
                    &ProjectAgentWakeCursor {
                        processed_through_inbox_id: Some(to.clone()),
                        processed_through_created_at: to_row
                            .map(|row| row.created_at)
                            .or(cursor.processed_through_created_at.clone()),
                        ..ProjectAgentWakeCursor::default()
                    },
                ))?;
                append_activity(
                    state,
                    store,
                    project_id,
                    "wake-enqueued",
                    Some(&coordinator),
                    active_goal.as_ref().and_then(|g| g["id"].as_str()),
                    None,
                    &format!("Resumed interrupted coordinator continuation {run_id}."),
                )
            });
            if recorded.is_ok() {
                super::schedule_digest(state, project_id);
            }
            recorded
        }
        Plan::Dispatch {
            eligible,
            automation_id,
            coordinator,
            active_goal,
            scan,
        } => {
            let (Some(first), Some(last)) = (eligible.first(), eligible.last()) else {
                return Ok(());
            };
            let receipt_id = wake_receipt_id(project_id, &first.id, &last.id);
            let existing = with_store(state, |store| {
                let existing = read_wake_run_id(store, project_id, &receipt_id)?;
                sql(store.save_project_agent_wake_cursor(
                    project_id,
                    &ProjectAgentWakeCursor {
                        processed_through_inbox_id: scan.0.clone(),
                        processed_through_created_at: scan.1.clone(),
                        frozen_from_inbox_id: Some(first.id.clone()),
                        frozen_to_inbox_id: Some(last.id.clone()),
                        coordinator_busy: true,
                        coordinator_busy_since: Some(now_iso()),
                    },
                ))?;
                Ok(existing)
            })?;
            let run_id = match existing {
                Some(run_id) => run_id,
                None => {
                    let dispatch = match dispatch_wake_continuation(
                        state,
                        project_id,
                        &receipt_id,
                        &automation_id,
                    )
                    .await
                    {
                        Ok(dispatch) => dispatch,
                        Err(err) => {
                            // Release the busy marker so the range is retried.
                            let _ = with_store(state, |store| {
                                let cursor = sql(store.get_project_agent_wake_cursor(project_id))?;
                                clear_wake_cursor(store, project_id, &cursor)
                            });
                            return Err(err);
                        }
                    };
                    let Some(run_id) = dispatch.run_id else {
                        return Ok(());
                    };
                    if dispatch.dispatched {
                        count_goal_continuation(state, project_id, active_goal.as_ref())?;
                    }
                    run_id
                }
            };
            let recorded = with_store(state, |store| {
                sql(store.save_project_agent_wake_cursor(
                    project_id,
                    &ProjectAgentWakeCursor {
                        processed_through_inbox_id: Some(last.id.clone()),
                        processed_through_created_at: Some(last.created_at.clone()),
                        ..ProjectAgentWakeCursor::default()
                    },
                ))?;
                append_activity(
                    state,
                    store,
                    project_id,
                    "wake-enqueued",
                    Some(&coordinator),
                    active_goal.as_ref().and_then(|g| g["id"].as_str()),
                    first.task_id.as_deref(),
                    &format!(
                        "Dispatched coordinator continuation {run_id}. Later events remain queued."
                    ),
                )
            });
            if recorded.is_ok() {
                super::schedule_digest(state, project_id);
            }
            recorded
        }
    }
}

/// The synchronous half of `process_pending_wakes`: scans the inbox, applies pause and
/// goal-limit rules, and decides whether a continuation goes out.
fn plan_wake(state: &AppState, store: &SqliteStore, project_id: &str) -> Result<Plan, String> {
    let Some(config) = sql(store.get_project_agent_config_row(project_id))? else {
        return Ok(Plan::Done);
    };
    let mut cursor = sql(store.get_project_agent_wake_cursor(project_id))?;
    let mut eligible = Vec::new();
    let mut scan_id = cursor.processed_through_inbox_id.clone();
    let mut scan_at = cursor.processed_through_created_at.clone();
    loop {
        let page = sql(store.list_project_agent_inbox_after(
            project_id,
            scan_at.as_deref(),
            scan_id.as_deref(),
            INBOX_PAGE,
        ))?;
        if page.is_empty() {
            break;
        }
        let found: Vec<_> = page.iter().filter(|e| e.eligible_wake).cloned().collect();
        if !found.is_empty() {
            eligible = found;
            break;
        }
        if let Some(last) = page.last() {
            scan_id = Some(last.id.clone());
            scan_at = Some(last.created_at.clone());
        }
    }
    // Paused or archived hubs keep their inbox rows; resume/unarchive re-drives them.
    if config.paused_at.is_some() || config.archived_at.is_some() {
        return Ok(Plan::Done);
    }
    let goal = sql(store.get_active_project_agent_goal(project_id))?;
    let at_limit = |g: &Value| {
        let limit = g
            .pointer("/limits/maxAutomaticContinuationsPerGoal")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX);
        g["continuationCount"].as_i64().unwrap_or_default() >= limit
    };
    if goal
        .as_ref()
        .is_some_and(|g| g["status"] == "paused" && at_limit(g))
    {
        return Ok(Plan::Done);
    }
    let active_goal = goal.filter(|g| g["status"] == "active");
    if let Some(g) = active_goal.as_ref().filter(|g| at_limit(g)) {
        let goal_id = g["id"].as_str().unwrap_or_default();
        let revision = g["revision"].as_i64().unwrap_or_default();
        if let Ok(updated) = sql(store.update_project_agent_goal(
            project_id,
            goal_id,
            revision,
            None,
            None,
            None,
            Some("paused"),
        ))? {
            publish_event(state, json!({ "type": "goal-upserted", "goal": updated }));
        }
        append_activity(
            state,
            store,
            project_id,
            "goal-paused",
            None,
            Some(goal_id),
            None,
            "Automatic coordinator continuations reached the goal limit. Resume after reviewing outcomes.",
        )?;
        return Ok(Plan::Done);
    }
    let frozen = match (
        cursor.coordinator_busy,
        cursor.frozen_from_inbox_id.clone(),
        cursor.frozen_to_inbox_id.clone(),
    ) {
        (true, Some(from), Some(to)) => Some((from, to)),
        _ => None,
    };
    if let Some((from, to)) = frozen {
        // Recovery: the process died (or runNow failed) after freezing this range.
        let run_id = read_wake_run_id(store, project_id, &wake_receipt_id(project_id, &from, &to))?;
        if run_id.is_none() {
            let Some(automation_id) = config.automation_id.clone() else {
                clear_wake_cursor(store, project_id, &cursor)?;
                return Ok(Plan::Done);
            };
            let live = cursor
                .coordinator_busy_since
                .as_deref()
                .and_then(age_of)
                .is_some_and(|age| age < COORDINATOR_BUSY_LIVE);
            if live && coordinator_mid_turn(store, &config.coordinator_thread_id)? {
                return Ok(Plan::Done);
            }
            return Ok(Plan::Recover {
                from,
                to,
                automation_id,
                coordinator: config.coordinator_thread_id,
                active_goal,
                run_id: None,
                cursor,
            });
        }
        return Ok(Plan::Recover {
            from,
            to,
            automation_id: config.automation_id.unwrap_or_default(),
            coordinator: config.coordinator_thread_id,
            active_goal,
            run_id,
            cursor,
        });
    }
    if cursor.coordinator_busy {
        // Busy with no frozen range: a crash between the busy mark and the freeze.
        clear_wake_cursor(store, project_id, &cursor)?;
        cursor.coordinator_busy = false;
        cursor.coordinator_busy_since = None;
    }
    if scan_id != cursor.processed_through_inbox_id {
        sql(store.save_project_agent_wake_cursor(
            project_id,
            &ProjectAgentWakeCursor {
                processed_through_inbox_id: scan_id.clone(),
                processed_through_created_at: scan_at.clone(),
                ..ProjectAgentWakeCursor::default()
            },
        ))?;
    }
    if eligible.is_empty() {
        return Ok(Plan::Done);
    }
    // A busy coordinator keeps the events queued for the next continuation.
    if coordinator_mid_turn(store, &config.coordinator_thread_id)? {
        return Ok(Plan::Done);
    }
    let Some(automation_id) = config.automation_id.clone() else {
        return Ok(Plan::Done);
    };
    if heartbeat_deferral(store, &automation_id, &config.coordinator_thread_id)?.is_some() {
        return Ok(Plan::Done);
    }
    Ok(Plan::Dispatch {
        eligible,
        automation_id,
        coordinator: config.coordinator_thread_id,
        active_goal,
        scan: (scan_id, scan_at),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkin_report_matches_shared_typescript_rules() {
        assert!(is_silent_coordinator_checkin_reply("  silent.!… "));
        assert!(is_silent_coordinator_checkin_reply(""));
        assert!(!is_silent_coordinator_checkin_reply("Worker A finished."));
        let messages = vec![
            json!({"role":"user","text":"hi","turnId":"t-0"}),
            json!({"id":"m","role":"user","text":"check in","turnId":null,"dispatchOrigin":"automation"}),
            json!({"role":"assistant","text":"  Worker A needs review. ","turnId":"t-1"}),
        ];
        assert_eq!(coordinator_checkin_turn_report(&messages, "t-0", None), None);
        assert_eq!(
            coordinator_checkin_turn_report(&messages, "t-1", Some("m")),
            Some((false, Some("  Worker A needs review. ".to_string())))
        );
        let silent = vec![
            json!({"role":"user","text":"check in","turnId":"t-2","dispatchOrigin":"automation"}),
            json!({"role":"assistant","text":"SILENT","turnId":null}),
        ];
        assert_eq!(
            coordinator_checkin_turn_report(&silent, "t-2", None),
            Some((true, Some("SILENT".to_string())))
        );
    }
}
