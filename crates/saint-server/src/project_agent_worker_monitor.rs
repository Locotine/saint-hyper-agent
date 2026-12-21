//! Deterministic hub worker monitoring: what Saint records and posts when a managed worker
//! settles or goes stuck.
//!
//! Ports TypeScript `workerHealth.ts` plus the settle half of
//! `ProjectAgentService.ingestSettledThreadEvent`:
//!
//! - A settle-class event of a tracked worker rewrites its `inbox/<thread>/report.md`
//!   settlement report (no volatile fields, so identical state writes nothing), with a
//!   `document-written` activity and, for a task, `reported` evidence.
//! - A fresh event of a managed worker posts one compact system row into the coordinator
//!   thread (`saint.worker.settled`, `saint.worker.stuck` or `saint.worker.needs-you`),
//!   updates the durable worker row by compare-and-set, and once every worker of the
//!   creation batch has ended posts the single `saint.workers.settled` roll-up.
//! - Rows carry deterministic command and activity ids, so a replayed event never posts
//!   twice. Paused and archived hubs keep recording state but post no rows.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::project_agent_documents as documents;
use crate::AppState;

const WORKER_INBOX_REPORT_FILE: &str = "report.md";
const WORKER_REPORT_ASSISTANT_TEXT_MAX_CHARS: usize = 4_000;
const WORKER_RESULT_LINE_MAX: usize = 140;

/// Settle outcomes that end a worker's monitoring (`TERMINAL_WORKER_SETTLE_OUTCOMES`).
const TERMINAL_WORKER_SETTLE_OUTCOMES: [&str; 5] =
    ["completed", "stopped", "failed", "interrupted", "missing"];

const WORKER_SETTLEMENT_REPORT_EVENTS: [&str; 3] = [
    "thread.turn-diff-completed",
    "thread.turn-interrupt-requested",
    "thread.session-stop-requested",
];

pub(super) fn is_terminal_outcome(outcome: Option<&str>) -> bool {
    outcome.is_some_and(|o| TERMINAL_WORKER_SETTLE_OUTCOMES.contains(&o))
}

pub(super) fn worker_inbox_report_path(thread_id: &str) -> String {
    format!("inbox/{thread_id}/{WORKER_INBOX_REPORT_FILE}")
}

pub(super) fn should_materialize_report(event_type: &str) -> bool {
    WORKER_SETTLEMENT_REPORT_EVENTS.contains(&event_type) || event_type.starts_with("worker.")
}

/// TypeScript `classifyWorkerSettlement`.
pub(super) fn classify_settlement(event_type: &str, session_status: Option<&str>) -> &'static str {
    let status = session_status.unwrap_or_default();
    if event_type.contains("interrupt")
        || status == "interrupted"
        || event_type == "worker.interrupted"
    {
        return "interrupted";
    }
    if status == "error"
        || matches!(
            event_type,
            "worker.error" | "worker.missing" | "worker.disconnected"
        )
    {
        return "failed";
    }
    if matches!(
        event_type,
        "thread.turn-diff-completed" | "worker.completed" | "worker.stopped"
    ) || event_type.contains("session-stop")
    {
        return "completed";
    }
    "updated"
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NoticeKind {
    Settle,
    Stuck,
}

/// One compact coordinator row (TypeScript `WorkerMonitorNotice`).
#[derive(Clone, Copy, Debug)]
pub(super) struct Notice {
    pub(super) kind: NoticeKind,
    pub(super) outcome: Option<&'static str>,
    pub(super) tone: &'static str,
    pub(super) marker: &'static str,
    pub(super) phrase: &'static str,
}

const CHECK: &str = "\u{2713}";
const WARN: &str = "\u{26a0}";
const CROSS: &str = "\u{2717}";

/// TypeScript `workerMonitorNoticeForEvent`.
pub(super) fn notice_for_event(event_type: &str) -> Option<Notice> {
    let settle = |outcome, tone, marker, phrase| Notice {
        kind: NoticeKind::Settle,
        outcome: Some(outcome),
        tone,
        marker,
        phrase,
    };
    let stuck = |tone, marker, phrase| Notice {
        kind: NoticeKind::Stuck,
        outcome: None,
        tone,
        marker,
        phrase,
    };
    Some(match event_type {
        "thread.turn-diff-completed" | "worker.completed" => {
            settle("completed", "info", CHECK, "finished")
        }
        "thread.session-stop-requested" | "worker.stopped" => {
            settle("stopped", "info", CHECK, "stopped")
        }
        "approval.requested" => settle(
            "waiting-approval",
            "approval",
            WARN,
            "is waiting for your approval",
        ),
        "user-input.requested" => settle("waiting-input", "approval", WARN, "needs your input"),
        "thread.turn-interrupt-requested" | "worker.interrupted" => {
            settle("interrupted", "error", WARN, "was interrupted")
        }
        "worker.error" => settle("failed", "error", CROSS, "failed"),
        "worker.missing" => settle("missing", "error", CROSS, "went missing"),
        "worker.disconnected" => settle("failed", "error", CROSS, "lost its session"),
        "worker.silent" => stuck("approval", WARN, "has not reported for over 10 minutes"),
        "worker.waiting-overdue" => stuck("approval", WARN, "has been waiting for over 5 minutes"),
        "worker.nudged" => stuck(
            "approval",
            WARN,
            "was nudged after 10 minutes without progress",
        ),
        "worker.recovery-redispatched" => stuck(
            "approval",
            WARN,
            "was interrupted and had its task re-dispatched",
        ),
        "worker.never-started" => stuck(
            "approval",
            WARN,
            "never started \u{2014} no session or turn within 3 minutes",
        ),
        "worker.tool-overtime" => stuck(
            "approval",
            WARN,
            "has a tool call running for over 45 minutes",
        ),
        "worker.needs-you" => stuck(
            "error",
            CROSS,
            "needs you \u{2014} automatic recovery is exhausted",
        ),
        _ => return None,
    })
}

/// TypeScript `formatWorkerMonitorRow`.
fn format_monitor_row(title: &str, marker: &str, phrase: &str) -> String {
    format!("{marker} {title} {phrase}")
}

/// First line of a structured result, clipped to 140 UTF-16 units like TypeScript.
fn clipped_result_line(result: Option<&str>) -> Option<String> {
    let line = result?.split('\n').next()?.trim();
    if line.is_empty() {
        return None;
    }
    Some(if line.encode_utf16().count() > WORKER_RESULT_LINE_MAX {
        format!(
            "{}...",
            documents::js_slice(line, WORKER_RESULT_LINE_MAX - 3)
        )
    } else {
        line.to_string()
    })
}

fn rollup_entry_label(outcome: &str) -> &'static str {
    match outcome {
        "completed" | "stopped" => CHECK,
        "failed" => "\u{2717} failed",
        "interrupted" => "\u{26a0} interrupted",
        "missing" => "\u{2717} missing",
        "waiting-approval" => "\u{26a0} needs approval",
        "waiting-input" => "\u{26a0} needs input",
        _ => "",
    }
}

/// One roll-up line (TypeScript `formatWorkerBatchRollup` input).
pub(super) struct RollupThread<'a> {
    pub(super) title: &'a str,
    pub(super) outcome: &'a str,
    pub(super) result: Option<&'a str>,
    pub(super) pr: Option<&'a str>,
}

/// TypeScript `formatWorkerBatchRollup`.
pub(super) fn format_batch_rollup(threads: &[RollupThread<'_>]) -> String {
    let count = threads.len();
    let noun = if count == 1 { "thread" } else { "threads" };
    let all_finished = threads
        .iter()
        .all(|t| t.outcome == "completed" || t.outcome == "stopped");
    let entries = threads
        .iter()
        .map(|thread| {
            let pr = thread
                .pr
                .filter(|pr| !pr.trim().is_empty())
                .map(|pr| format!(" \u{2014} {pr}"))
                .unwrap_or_default();
            if let Some(result) = clipped_result_line(thread.result) {
                return format!("{}: {result}{pr}", thread.title);
            }
            let missing = if thread.outcome == "completed" {
                " \u{2014} no result filed"
            } else {
                ""
            };
            format!(
                "{} {}{missing}{pr}",
                thread.title,
                rollup_entry_label(thread.outcome)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    if all_finished {
        format!("All {count} {noun} finished: {entries}")
    } else {
        format!("All {count} {noun} are done: {entries}")
    }
}

/// TypeScript `lastAssistantTextFromMessages`.
pub(super) fn last_assistant_text(messages: &[Value]) -> Option<String> {
    messages.iter().rev().find_map(|message| {
        if message["role"] != "assistant" {
            return None;
        }
        let text = message["text"].as_str().unwrap_or_default().trim();
        if text.is_empty() {
            return None;
        }
        Some(
            if text.encode_utf16().count() > WORKER_REPORT_ASSISTANT_TEXT_MAX_CHARS {
                format!(
                    "{}\n\n[truncated]",
                    documents::js_slice(text, WORKER_REPORT_ASSISTANT_TEXT_MAX_CHARS)
                )
            } else {
                text.to_string()
            },
        )
    })
}

/// TypeScript `formatWorkerSettlementReport`. No volatile fields: identical thread state
/// renders the identical report, so the unchanged-skip of the system write matches.
pub(super) fn format_settlement_report(
    title: &str,
    thread_id: &str,
    event_type: &str,
    status: Option<&str>,
    last_error: Option<&str>,
    last_assistant_text: Option<&str>,
) -> String {
    let outcome = classify_settlement(event_type, status);
    let error = last_error
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .unwrap_or("none");
    let last_reply = last_assistant_text
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("(none)");
    [
        "# Worker report".to_string(),
        String::new(),
        format!("- Thread: {title}"),
        format!("- Thread id: {thread_id}"),
        format!("- Event: {event_type}"),
        format!("- Status: {}", status.unwrap_or("unknown")),
        format!("- Outcome: {outcome}"),
        String::new(),
        "## Error".to_string(),
        String::new(),
        error.to_string(),
        String::new(),
        "## Last reply".to_string(),
        String::new(),
        last_reply.to_string(),
        String::new(),
    ]
    .join("\n")
}

fn read<T>(
    state: &AppState,
    f: impl FnOnce(&saint_sqlite::SqliteStore) -> Result<T, saint_sqlite::SqliteStoreError>,
) -> Result<T, String> {
    let db = state.db.as_ref().ok_or("Database unavailable")?;
    let guard = db
        .lock()
        .map_err(|_| "Database lock poisoned".to_string())?;
    f(&guard).map_err(|e| e.to_string())
}

/// A settle-class event of a tracked worker (task assignee or managed worker), after its
/// inbox row was recorded.
pub(super) struct TrackedEvent {
    pub(super) project_id: String,
    pub(super) thread_id: String,
    pub(super) source_event_id: String,
    pub(super) event_type: String,
    pub(super) task_id: Option<String>,
    pub(super) inserted: bool,
    pub(super) coordinator_thread_id: String,
    pub(super) suppress_rows: bool,
    pub(super) created_at: String,
}

/// The settlement report, monitor row and roll-up for one tracked worker event (the tail of
/// TypeScript `ingestSettledThreadEvent`). Failures are logged: the inbox row is already
/// durable, so the wake still goes out.
pub(super) async fn record_tracked_event(state: &Arc<AppState>, event: &TrackedEvent) {
    if should_materialize_report(&event.event_type) {
        if let Err(err) = write_settlement_report(state, event) {
            tracing::warn!(thread_id = %event.thread_id, %err, "worker settlement report failed");
        }
    }
    if !event.inserted {
        return;
    }
    let worker = match read(state, |s| {
        s.find_project_agent_managed_worker_by_thread(&event.thread_id)
    }) {
        Ok(Some(worker)) => worker,
        Ok(None) => return,
        Err(err) => {
            tracing::warn!(thread_id = %event.thread_id, %err, "managed worker lookup failed");
            return;
        }
    };
    let shell = read(state, |s| s.get_thread_shell_json(&event.thread_id))
        .ok()
        .flatten();
    let pr_url = shell
        .as_ref()
        .and_then(|shell| shell.pointer("/lastKnownPr/url"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let input = MonitorEvent {
        worker,
        event_type: &event.event_type,
        source_event_id: &event.source_event_id,
        created_at: &event.created_at,
        coordinator_thread_id: &event.coordinator_thread_id,
        task_id: event.task_id.as_deref(),
        suppress_rows: event.suppress_rows,
        pr_url: pr_url.as_deref(),
    };
    if let Err(err) = record_worker_monitor_event(state, &input).await {
        tracing::warn!(thread_id = %event.thread_id, %err, "worker monitor row failed");
    }
}

fn write_settlement_report(state: &AppState, event: &TrackedEvent) -> Result<(), String> {
    let shell = read(state, |s| s.get_thread_shell_json(&event.thread_id))?;
    let messages = if shell.is_some() {
        read(state, |s| s.list_thread_messages_json(&event.thread_id))?
    } else {
        Vec::new()
    };
    let title = shell
        .as_ref()
        .and_then(|s| s["title"].as_str())
        .unwrap_or("Worker thread")
        .to_string();
    let status = shell
        .as_ref()
        .and_then(|s| s.pointer("/session/status"))
        .and_then(Value::as_str);
    let last_error = shell
        .as_ref()
        .and_then(|s| s.pointer("/session/lastError"))
        .and_then(Value::as_str);
    let last_reply = last_assistant_text(&messages);
    let outcome = classify_settlement(&event.event_type, status);
    let report = format_settlement_report(
        &title,
        &event.thread_id,
        &event.event_type,
        status,
        last_error,
        last_reply.as_deref(),
    );
    let path = worker_inbox_report_path(&event.thread_id);
    let source = json!({ "threadId": event.thread_id, "path": path });
    // A failed write only skips the activity and evidence, like TypeScript.
    let rewritten = documents::upsert_system_document_from(
        state,
        &event.project_id,
        &path,
        &report,
        Some(&event.thread_id),
        &json!([source]),
    )
    .unwrap_or(false);
    if !(event.inserted || rewritten) {
        return Ok(());
    }
    let goal_id = match event.task_id.as_deref() {
        Some(task_id) => read(state, |s| {
            s.get_project_agent_task(&event.project_id, task_id)
        })?
        .and_then(|task| task["goalId"].as_str().map(ToString::to_string)),
        None => None,
    };
    let _ = documents::append_activity_for_goal(
        state,
        &event.project_id,
        "document-written",
        "system",
        Some(&event.thread_id),
        goal_id.as_deref(),
        event.task_id.as_deref(),
        Some(&json!({ "path": path, "threadId": event.thread_id })),
        &format!("Worker {title} reported: {outcome}."),
    );
    if let Some(task_id) = event.task_id.as_deref() {
        let summary = documents::js_slice(&report, 4_000);
        let summary = match summary.trim() {
            "" => "Worker settlement report.",
            trimmed => trimmed,
        };
        let turn_id = shell
            .as_ref()
            .and_then(|s| s.pointer("/latestTurn/turnId"))
            .and_then(Value::as_str);
        let _ = read(state, |s| {
            s.insert_project_agent_evidence_from(
                &event.project_id,
                Some(task_id),
                None,
                "message",
                "reported",
                "system",
                Some(&event.thread_id),
                Some(&event.thread_id),
                turn_id,
                summary,
            )
        });
    }
    Ok(())
}

/// One settle or stuck event of a managed worker (TypeScript `recordWorkerMonitorEvent`).
pub(super) struct MonitorEvent<'a> {
    pub(super) worker: Value,
    pub(super) event_type: &'a str,
    pub(super) source_event_id: &'a str,
    pub(super) created_at: &'a str,
    pub(super) coordinator_thread_id: &'a str,
    pub(super) task_id: Option<&'a str>,
    pub(super) suppress_rows: bool,
    pub(super) pr_url: Option<&'a str>,
}

pub(super) async fn record_worker_monitor_event(
    state: &Arc<AppState>,
    input: &MonitorEvent<'_>,
) -> Result<(), String> {
    let Some(notice) = notice_for_event(input.event_type) else {
        return Ok(());
    };
    let worker = &input.worker;
    let settled_outcome = worker["settleOutcome"].as_str();
    // A terminal settle already reported: a replayed stop or the health loop's status pass
    // must not post a second row, and a settled worker cannot go stuck.
    if is_terminal_outcome(settled_outcome)
        && (notice.kind == NoticeKind::Stuck || notice.outcome == settled_outcome)
    {
        return Ok(());
    }
    let result_phrase =
        clipped_result_line(worker["resultSummary"].as_str()).unwrap_or_else(|| {
            if notice.outcome == Some("completed") {
                format!("{} \u{2014} no result filed", notice.phrase)
            } else {
                notice.phrase.to_string()
            }
        });
    let mut thread_payload = json!({
        "threadId": worker["threadId"],
        "title": worker["title"],
        "outcome": notice.outcome,
        "projectId": worker["projectId"],
    });
    if worker["resultSummary"]
        .as_str()
        .is_some_and(|r| !r.is_empty())
    {
        thread_payload["result"] = worker["resultSummary"].clone();
    }
    if let Some(pr) = input.pr_url {
        thread_payload["pr"] = json!(pr);
    }
    let title = worker["title"].as_str().unwrap_or_default();
    if notice.kind == NoticeKind::Stuck {
        if input.suppress_rows {
            return Ok(());
        }
        let needs_you = input.event_type == "worker.needs-you";
        let mut payload = json!({
            "source": "worker_monitor",
            "eventType": input.event_type,
            "marker": notice.marker,
            "phrase": result_phrase,
            "thread": thread_payload,
        });
        if needs_you {
            payload["actions"] = json!(["retry", "stop", "open"]);
        }
        post_monitor_row(
            state,
            input.coordinator_thread_id,
            &format!("stuck:{}", input.source_event_id),
            notice.tone,
            if needs_you {
                "saint.worker.needs-you"
            } else {
                "saint.worker.stuck"
            },
            &format_monitor_row(title, notice.marker, &result_phrase),
            payload,
            input.created_at,
        )
        .await;
        return Ok(());
    }
    let Some(persisted) = persist_worker_settlement(
        state,
        worker,
        notice.outcome.unwrap_or_default(),
        input.task_id,
        input.created_at,
    )?
    else {
        return Ok(());
    };
    let row_phrase = match input.pr_url {
        Some(pr) if notice.outcome == Some("completed") => {
            format!("{result_phrase} \u{2014} {pr}")
        }
        _ => result_phrase,
    };
    if !input.suppress_rows {
        post_monitor_row(
            state,
            input.coordinator_thread_id,
            &format!("settle:{}", input.source_event_id),
            notice.tone,
            "saint.worker.settled",
            &format_monitor_row(title, notice.marker, &row_phrase),
            json!({
                "source": "worker_monitor",
                "eventType": input.event_type,
                "marker": notice.marker,
                "phrase": row_phrase,
                "thread": thread_payload,
            }),
            input.created_at,
        )
        .await;
    }
    post_worker_batch_rollup(
        state,
        &persisted,
        input.coordinator_thread_id,
        input.created_at,
        input.suppress_rows,
        input.task_id,
        input.pr_url,
    )
    .await
}

/// TypeScript `persistWorkerSettlement`: settles the worker row by compare-and-set, re-reads
/// once on a miss. `None` when the row vanished or moved twice.
pub(super) fn persist_worker_settlement(
    state: &AppState,
    worker: &Value,
    outcome: &str,
    task_id: Option<&str>,
    created_at: &str,
) -> Result<Option<Value>, String> {
    let waiting = outcome == "waiting-approval" || outcome == "waiting-input";
    let mut updated = worker.clone();
    if let Some(task_id) = task_id {
        updated["taskId"] = json!(task_id);
    }
    updated["settledAt"] = json!(created_at);
    updated["settleOutcome"] = json!(outcome);
    updated["waitingSince"] = if waiting {
        if worker["waitingSince"].is_string() {
            worker["waitingSince"].clone()
        } else {
            json!(created_at)
        }
    } else {
        Value::Null
    };
    // Only a genuine success resets the recovery count; the ladder's own re-dispatches keep
    // it so the cap cannot loop forever.
    if outcome == "completed" {
        updated["recoveriesUsed"] = json!(0);
    }
    for key in [
        "stuckKind",
        "stuckSince",
        "recoveryEpisode",
        "nudgeAt",
        "needsYouAt",
    ] {
        updated[key] = Value::Null;
    }
    updated["recoveryStep"] = json!(0);
    updated["needsYou"] = json!(false);
    updated["updatedAt"] = json!(created_at);
    let expected = worker["updatedAt"].as_str().unwrap_or_default();
    if read(state, |s| {
        s.save_project_agent_managed_worker_monitor(&updated, expected)
    })? {
        return Ok(Some(updated));
    }
    // A concurrent write moved the row: apply the settle facts on top of it once.
    let thread_id = worker["threadId"].as_str().unwrap_or_default();
    let Some(fresh) = read(state, |s| {
        s.find_project_agent_managed_worker_by_thread(thread_id)
    })?
    else {
        return Ok(None);
    };
    if fresh["taskId"].is_string() {
        updated["taskId"] = fresh["taskId"].clone();
    }
    updated["updatedAt"] = fresh["updatedAt"].clone();
    let fresh_stamp = fresh["updatedAt"].as_str().unwrap_or_default();
    Ok(read(state, |s| {
        s.save_project_agent_managed_worker_monitor(&updated, fresh_stamp)
    })?
    .then_some(updated))
}

/// TypeScript `postWorkerMonitorRow`: a system activity in the coordinator thread with
/// deterministic ids. A failed post is dropped, like TypeScript's non-strict rows.
#[allow(clippy::too_many_arguments)]
async fn post_monitor_row(
    state: &Arc<AppState>,
    coordinator_thread_id: &str,
    source_key: &str,
    tone: &str,
    kind: &str,
    summary: &str,
    payload: Value,
    created_at: &str,
) {
    let id = format!("agent-monitor:{source_key}");
    let command = json!({
        "type": "thread.activity.append",
        "commandId": id,
        "threadId": coordinator_thread_id,
        "activity": {
            "id": id,
            "tone": tone,
            "kind": kind,
            "summary": summary,
            "payload": payload,
            "turnId": Value::Null,
            "createdAt": created_at,
        },
        "createdAt": created_at,
    });
    if let Err(err) = crate::rpc::orchestration::dispatch_command(state.clone(), command).await {
        tracing::debug!(%coordinator_thread_id, err = %err.message, "worker monitor row dropped");
    }
}

/// TypeScript `postWorkerBatchRollup`: once every worker of a creation batch (and, for a
/// Hub batch, every work item of its scope) has ended, one roll-up row per distinct settled
/// state.
async fn post_worker_batch_rollup(
    state: &Arc<AppState>,
    worker: &Value,
    coordinator_thread_id: &str,
    created_at: &str,
    suppress_rows: bool,
    task_id: Option<&str>,
    pr_url: Option<&str>,
) -> Result<(), String> {
    let project_id = worker["projectId"].as_str().unwrap_or_default();
    let batch_id = worker["batchId"].as_str().unwrap_or_default();
    let thread_id = worker["threadId"].as_str().unwrap_or_default();
    let batch = read(state, |s| {
        s.list_project_agent_managed_workers_by_batch(project_id, batch_id)
    })?;
    // The just-written row is freshest.
    let peers: Vec<Value> = batch
        .into_iter()
        .map(|row| {
            if row["threadId"] == thread_id {
                worker.clone()
            } else {
                row
            }
        })
        .collect();
    let settled = |row: &Value| {
        row["settledAt"].is_string() && is_terminal_outcome(row["settleOutcome"].as_str())
    };
    let mut unstarted = Vec::new();
    if batch_id.starts_with("hub-work-batch:") {
        let Some(anchor) = read(state, |s| s.find_hub_work_by_worker(thread_id))? else {
            return Ok(());
        };
        let items: Vec<Value> = read(state, |s| s.list_hub_work(project_id))?
            .into_iter()
            .filter(|record| record["scopeKey"] == anchor["scopeKey"])
            .collect();
        let open = items
            .iter()
            .any(|record| match record["workerThreadId"].as_str() {
                None => record["state"] != "failed" && record["state"] != "cancelled",
                Some(worker_thread) => !peers
                    .iter()
                    .find(|peer| peer["threadId"] == worker_thread)
                    .is_some_and(settled),
            });
        if open {
            return Ok(());
        }
        unstarted = items
            .into_iter()
            .filter(|record| record["workerThreadId"].is_null())
            .collect();
    }
    if suppress_rows || peers.len() + unstarted.len() <= 1 || !peers.iter().all(settled) {
        return Ok(());
    }
    let signature = peers
        .iter()
        .map(|row| row["settleOutcome"].as_str().unwrap_or("pending"))
        .collect::<Vec<_>>()
        .join("|");
    let rollup_key = format!("{batch_id}:{signature}");
    let inserted = read(state, |s| {
        s.insert_project_agent_inbox_event(
            project_id,
            thread_id,
            &format!("worker-batch:{rollup_key}"),
            "workers.settled",
            task_id,
            true,
            created_at,
        )
    })?;
    if !inserted {
        return Ok(());
    }
    let peer_prs: Vec<Option<String>> = peers
        .iter()
        .map(|row| {
            if row["threadId"] == thread_id {
                return pr_url.map(ToString::to_string);
            }
            let peer = row["threadId"].as_str().unwrap_or_default();
            read(state, |s| s.get_thread_shell_json(peer))
                .ok()
                .flatten()
                .and_then(|shell| shell.pointer("/lastKnownPr/url").cloned())
                .and_then(|url| url.as_str().map(ToString::to_string))
        })
        .collect();
    let lines: Vec<RollupThread<'_>> = peers
        .iter()
        .zip(&peer_prs)
        .map(|(row, pr)| RollupThread {
            title: row["title"].as_str().unwrap_or_default(),
            outcome: row["settleOutcome"].as_str().unwrap_or("failed"),
            result: row["resultSummary"].as_str(),
            pr: pr.as_deref(),
        })
        .collect();
    let threads: Vec<Value> = peers
        .iter()
        .zip(&peer_prs)
        .map(|(row, pr)| {
            json!({
                "threadId": row["threadId"],
                "title": row["title"],
                "outcome": row["settleOutcome"].as_str().unwrap_or("failed"),
                "result": row["resultSummary"],
                "pr": pr,
            })
        })
        .collect();
    let all_finished = lines
        .iter()
        .all(|t| t.outcome == "completed" || t.outcome == "stopped");
    let mut summary = vec![format_batch_rollup(&lines)];
    summary.extend(unstarted.iter().map(|item| {
        format!(
            "{}: {} before starting.",
            item["title"].as_str().unwrap_or_default(),
            item["state"].as_str().unwrap_or_default()
        )
    }));
    post_monitor_row(
        state,
        coordinator_thread_id,
        &format!("rollup:{rollup_key}"),
        if all_finished { "info" } else { "approval" },
        "saint.workers.settled",
        &summary.join("\n"),
        json!({ "source": "worker_monitor", "batchId": batch_id, "threads": threads }),
        created_at,
    )
    .await;
    Ok(())
}

/// TypeScript `WORKER_RECOVERY_COMMAND_PREFIX`.
pub(super) const WORKER_RECOVERY_COMMAND_PREFIX: &str = "agent-recovery:";

/// TypeScript `recordWorkerTurnRequest`: who started a managed worker's active turn decides
/// whether the recovery ladder may steer it, and a coordinator or ladder turn on a settled
/// worker re-arms monitoring so its next settle reports again.
pub(super) fn record_worker_turn_request(
    state: &AppState,
    thread_id: &str,
    command_id: Option<&str>,
    dispatch_origin: Option<&str>,
    created_at: &str,
) {
    let Ok(Some(worker)) = read(state, |s| {
        s.find_project_agent_managed_worker_by_thread(thread_id)
    }) else {
        return;
    };
    let origin = if dispatch_origin == Some("user") {
        "user"
    } else if command_id.is_some_and(|c| c.starts_with(WORKER_RECOVERY_COMMAND_PREFIX)) {
        "ladder"
    } else {
        "coordinator"
    };
    let mut updated = worker.clone();
    updated["activeTurnOrigin"] = json!(origin);
    if let Some(command_id) = command_id {
        updated["activeTurnCommandId"] = json!(command_id);
    }
    if origin != "user" {
        for key in ["settledAt", "settleOutcome", "waitingSince", "needsYouAt"] {
            updated[key] = Value::Null;
        }
        updated["needsYou"] = json!(false);
    }
    updated["updatedAt"] = json!(created_at);
    let expected = worker["updatedAt"].as_str().unwrap_or_default();
    if read(state, |s| {
        s.save_project_agent_managed_worker_monitor(&updated, expected)
    })
    .unwrap_or(false)
    {
        return;
    }
    // A ladder claim or settle landed in between: keep its monitor state and reapply only
    // the ownership and re-arm facts.
    let Ok(Some(fresh)) = read(state, |s| {
        s.find_project_agent_managed_worker_by_thread(thread_id)
    }) else {
        return;
    };
    for key in [
        "stuckKind",
        "stuckSince",
        "recoveryEpisode",
        "recoveryStep",
        "nudgeAt",
        "recoveriesUsed",
        "needsYou",
        "needsYouAt",
        "updatedAt",
    ] {
        updated[key] = fresh[key].clone();
    }
    let stamp = fresh["updatedAt"].as_str().unwrap_or_default();
    let _ = read(state, |s| {
        s.save_project_agent_managed_worker_monitor(&updated, stamp)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_and_rollups_read_like_typescript() {
        let finished = notice_for_event("thread.turn-diff-completed").unwrap();
        assert_eq!(finished.outcome, Some("completed"));
        assert_eq!(
            format_monitor_row("Docs", finished.marker, finished.phrase),
            "\u{2713} Docs finished"
        );
        assert!(notice_for_event("thread.session-set").is_none());
        assert_eq!(
            notice_for_event("worker.needs-you").unwrap().kind,
            NoticeKind::Stuck
        );
        let long = "x".repeat(150);
        assert_eq!(
            format_batch_rollup(&[
                RollupThread {
                    title: "A",
                    outcome: "completed",
                    result: Some(&long),
                    pr: Some("https://pr/1"),
                },
                RollupThread {
                    title: "B",
                    outcome: "completed",
                    result: None,
                    pr: None,
                },
            ]),
            format!(
                "All 2 threads finished: A: {}... \u{2014} https://pr/1, B \u{2713} \u{2014} no result filed",
                "x".repeat(137)
            )
        );
        assert_eq!(
            format_batch_rollup(&[RollupThread {
                title: "C",
                outcome: "failed",
                result: Some("  \nlater"),
                pr: Some("  "),
            }]),
            "All 1 thread are done: C \u{2717} failed"
        );
    }

    #[test]
    fn settlement_reports_classify_and_truncate_like_typescript() {
        assert_eq!(
            classify_settlement("thread.turn-diff-completed", Some("error")),
            "failed"
        );
        assert_eq!(
            classify_settlement("thread.turn-interrupt-requested", None),
            "interrupted"
        );
        assert_eq!(
            classify_settlement("thread.session-stop-requested", Some("ready")),
            "completed"
        );
        assert_eq!(classify_settlement("worker.silent", None), "updated");
        assert!(should_materialize_report("worker.silent"));
        assert!(!should_materialize_report("approval.requested"));
        let long = "é".repeat(4_001);
        let messages = vec![
            json!({ "role": "assistant", "text": long }),
            json!({ "role": "assistant", "text": "   " }),
            json!({ "role": "user", "text": "hi" }),
        ];
        let text = last_assistant_text(&messages).unwrap();
        assert!(text.ends_with("\n\n[truncated]"));
        assert_eq!(text.chars().count(), 4_000 + "\n\n[truncated]".len());
        assert_eq!(
            format_settlement_report("T", "t-1", "worker.error", None, Some("  "), None),
            "# Worker report\n\n- Thread: T\n- Thread id: t-1\n- Event: worker.error\n- Status: unknown\n- Outcome: failed\n\n## Error\n\nnone\n\n## Last reply\n\n(none)\n"
        );
    }
}
