//! Settles what the previous server process left open (TypeScript
//! `startupTurnReconciliation.ts`). Provider processes end with the server, so nothing else would
//! ever finish a turn, answer a request or end a task that was open when it was killed, and the
//! thread would look busy for good.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
    time::Duration,
};

use saint_sqlite::{repo_startup::RunningThread, SqliteStoreError};
use serde_json::{json, Value};

use super::{
    dispatch_command, emit_activity, emit_domain_event, existing_thread_session_meta, now_iso,
    seal_assistant_message, settle_thread_session,
};
use crate::AppState;

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    let text = value[key].as_str().map(str::trim)?;
    (!text.is_empty()).then_some(text)
}

/// Runs before the server accepts requests, while no turn of its own exists.
pub fn settle_previous_process(state: &AppState) -> Result<(), SqliteStoreError> {
    let Some(db) = &state.db else {
        return Ok(());
    };
    let (requests, threads, activities) = {
        let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        db.complete_handoffs()?;
        db.put_messages_before_their_turns()?;
        let requests = db.open_interactions()?;
        db.close_interactions(None)?;
        (requests, db.threads_left_running()?, db.task_activities()?)
    };
    for request in &requests {
        let approval = request.kind == "approval";
        let request_type = request.request_type.as_deref().unwrap_or("tool_approval");
        crate::provider_runtime::emit_withdrawn(
            state,
            &request.thread_id,
            request.turn_id.as_deref().unwrap_or_default(),
            &request.request_id,
            approval.then_some(request_type),
        );
    }
    let tasks = open_tasks(&activities);
    for ((thread_id, task_id), task) in &tasks {
        let mut payload = json!({ "taskId": task_id, "status": "stopped" });
        for key in ["toolUseId", "workflowTaskId"] {
            if let Some(id) = text(&task.payload, key) {
                payload[key] = json!(id);
            }
        }
        let turn_id = task.turn_id.unwrap_or_default();
        let (kind, summary) = ("task.completed", "Task stopped");
        emit_activity(state, thread_id, turn_id, "info", kind, summary, payload);
    }
    for thread in &threads {
        settle_thread(state, db, thread)?;
    }
    // After the turns: a run ends the way its turn did.
    let runs = db
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .interrupt_abandoned_automation_runs()?;
    if runs > 0 {
        tracing::info!(
            runs,
            "Ended the automation runs of the previous server process"
        );
    }
    if !(requests.is_empty() && threads.is_empty() && tasks.is_empty()) {
        tracing::info!(
            requests = requests.len(),
            threads = threads.len(),
            tasks = tasks.len(),
            "Settled what the previous server process left open"
        );
    }
    Ok(())
}

/// Sends the messages that waited for a turn when the previous server ended, in their order.
pub async fn send_waiting_messages(state: &AppState) {
    let Some(db) = &state.db else { return };
    let waiting = {
        let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        db.waiting_messages().and_then(|waiting| {
            let with_message = |w: saint_sqlite::repo_queue::WaitingMessage| {
                let message = db.thread_message_json(&w.thread_id, &w.message_id)?;
                Ok(message.map(|message| (w, message)))
            };
            let all: Result<Vec<_>, SqliteStoreError> =
                waiting.into_iter().map(with_message).collect();
            Ok(all?.into_iter().flatten().collect::<Vec<_>>())
        })
    };
    let waiting = match waiting {
        Ok(waiting) => waiting,
        Err(error) => {
            tracing::warn!(%error, "Could not read the waiting messages");
            return;
        }
    };
    for (entry, message) in waiting {
        let mut command = json!({
            "type": "thread.turn.start",
            "commandId": format!("waiting-message:{}", entry.sequence),
            "threadId": entry.thread_id,
            "message": { "messageId": entry.message_id, "role": "user", "text": message["text"] },
            // The turn it was to interrupt ended with the server.
            "dispatchMode": "queue",
            // An open review does not refuse it: it waits for the answer with the others.
            "behindReview": true,
        });
        for key in ["attachments", "skills", "mentions"] {
            if message[key].is_array() {
                command["message"][key] = message[key].clone();
            }
        }
        let kept = [
            "modelSelection",
            "runtimeMode",
            "interactionMode",
            "dispatchOrigin",
            "intoLiveTurn",
            "sourceProposedPlan",
        ];
        for key in kept {
            if !entry.queued[key].is_null() {
                command[key] = entry.queued[key].clone();
            }
        }
        if let Err(error) = dispatch_command(Arc::new(state.clone()), command).await {
            let thread_id = &entry.thread_id;
            tracing::warn!(thread_id, error = %error.message, "Could not send a waiting message");
            // Nothing would ever send it; as after a Stop, the next turn hands it over.
            if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
                let saved = db.stop_waiting_message(thread_id, &entry.message_id);
                super::warn_unsaved("queue state", saved);
            }
            let text = format!(
                "A message that waited when Saint closed was not sent: {} The agent reads it with your next message.",
                error.message
            );
            emit_activity(
                state,
                thread_id,
                "",
                "error",
                "runtime.error",
                "Waiting message not sent",
                json!({ "message": text }),
            );
        }
    }
}

/// Ends the thread's unfinished answer, turn and session.
fn settle_thread(
    state: &AppState,
    db: &std::sync::Mutex<saint_sqlite::SqliteStore>,
    thread: &RunningThread,
) -> Result<(), SqliteStoreError> {
    let thread_id = &thread.thread_id;
    let messages = db
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .list_thread_messages_json(thread_id)?;
    let unfinished = messages
        .iter()
        .filter(|message| message["role"] == "assistant" && message["streaming"] == true);
    for message in unfinished {
        let field = |key| message[key].as_str().unwrap_or_default();
        seal_assistant_message(
            state,
            thread_id,
            field("turnId"),
            field("id"),
            field("createdAt"),
            field("text"),
        );
    }
    // A session that ended keeps how it did; only its turn is still named.
    let (status, error) = match thread.status.as_deref() {
        Some(status) if !thread.has_open_turn && !is_working(status) => {
            (status, thread.last_error.as_deref())
        }
        _ => ("interrupted", None),
    };
    settle_thread_session(
        state,
        thread_id,
        status,
        thread.provider_name.as_deref(),
        thread.provider_instance_id.as_deref(),
        thread.runtime_mode.as_deref(),
        error,
    );
    let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    db.interrupt_open_turns(thread_id)?;
    Ok(())
}

const WATCH: Duration = Duration::from_secs(15);

/// Settles threads that stay running without a turn, such as after a failed write to the
/// database (TypeScript `ProviderRuntimeReconciler.ts`). One look may fall between two steps of a
/// turn that starts or ends, so a thread has to be stuck twice in a row.
pub fn spawn_stuck_thread_watcher(state: AppState) {
    tokio::spawn(async move {
        let mut suspects = HashSet::new();
        loop {
            tokio::time::sleep(WATCH).await;
            match settle_stuck(&state, &suspects) {
                Ok(stuck) => suspects = stuck,
                Err(error) => tracing::warn!(%error, "Could not look for stuck threads"),
            }
            for thread_id in state.turn_runtime.active_thread_ids().await {
                restore_live_turn(&state, &thread_id).await;
            }
        }
    });
}

/// Shows a turn of this process as running again after something else, such as a second server on
/// the same database, marked it as interrupted. A turn that is stopped leaves the runtime before
/// it is marked, so a turn that is still there was not stopped. True when the turn was restored.
pub(super) async fn restore_live_turn(state: &AppState, thread_id: &str) -> bool {
    let Some(turn_id) = state.turn_runtime.active_turn_id(thread_id).await else {
        return false;
    };
    let Some(db) = &state.db else {
        return false;
    };
    let (provider, instance, runtime_mode) = existing_thread_session_meta(state, thread_id);
    let runtime_mode = runtime_mode.as_deref().unwrap_or("full-access");
    let now = now_iso();
    {
        let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let saved = db
            .reopen_interrupted_turn(thread_id, &turn_id)
            .and_then(|reopened| {
                if reopened {
                    db.upsert_thread_session(
                        thread_id,
                        "running",
                        provider.as_deref(),
                        instance.as_deref(),
                        runtime_mode,
                        Some(&turn_id),
                        None,
                        &now,
                    )?;
                }
                Ok(reopened)
            });
        match saved {
            Ok(true) => {}
            Ok(false) => return false,
            Err(error) => {
                tracing::warn!(%error, thread_id, "Could not restore a running turn");
                return false;
            }
        }
    }
    let session = json!({
        "threadId": thread_id,
        "status": "running",
        "providerName": provider,
        "providerInstanceId": instance,
        "runtimeMode": runtime_mode,
        "activeTurnId": turn_id,
        "lastError": null,
        "lastActivityAt": now,
        "lastProgressAt": now,
        "updatedAt": now,
    });
    let payload = json!({ "threadId": thread_id, "session": session });
    emit_domain_event(state, "thread", thread_id, "thread.session-set", None, payload);
    tracing::warn!(thread_id, turn_id, "Restored a running turn that was marked as interrupted");
    true
}

/// Settles the `suspects` that are still stuck and returns the threads that now seem to be.
fn settle_stuck(
    state: &AppState,
    suspects: &HashSet<String>,
) -> Result<HashSet<String>, SqliteStoreError> {
    let Some(db) = &state.db else {
        return Ok(HashSet::new());
    };
    let lock = || db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let running = lock().threads_left_running()?;
    let mut stuck = HashSet::new();
    for thread in running {
        let id = &thread.thread_id;
        let row = lock().get_thread_shell_json(id)?.unwrap_or_default();
        // A subagent works for its parent, which ends it.
        let worker = row["parentThreadId"].as_str().unwrap_or(id);
        let runtime = &state.turn_runtime;
        if runtime.is_occupied(worker) || runtime.works_in_background(worker) {
            continue;
        }
        if !suspects.contains(id) {
            stuck.insert(id.clone());
            continue;
        }
        settle_thread(state, db, &thread)?;
        let turn_id = text(&row["latestTurn"], "turnId").unwrap_or_default();
        let payload = json!({
            "provider": thread.provider_name,
            "action": "settle-interrupted",
            "reason": "The provider session is no longer active for the projected running turn.",
            "projectedTurnId": Some(turn_id).filter(|id| !id.is_empty()),
            "runtimeTurnId": null,
        });
        let (kind, summary) = (
            "provider.runtime.reconciled",
            "Saint recovered a stale running state",
        );
        emit_activity(state, id, turn_id, "info", kind, summary, payload);
        tracing::warn!(thread_id = %id, "Settled a thread that ran without a turn");
    }
    Ok(stuck)
}

fn is_working(status: &str) -> bool {
    matches!(status, "running" | "starting" | "connecting")
}

struct Task<'a> {
    turn_id: Option<&'a str>,
    payload: Value,
}

/// The tasks without an end, by thread and task id. Follows what the web counts as open work: a
/// start or a move to the background opens a task, an end or a pause closes it.
fn open_tasks(
    activities: &[saint_sqlite::repo_startup::TaskActivity],
) -> BTreeMap<(&str, String), Task<'_>> {
    let mut open: BTreeMap<(&str, String), Task<'_>> = BTreeMap::new();
    for activity in activities {
        let payload = &activity.payload;
        let turn_id = activity.turn_id.as_deref();
        let key = |id: &str| (activity.thread_id.as_str(), id.to_string());
        let unnamed = || Task {
            turn_id,
            payload: Value::Null,
        };
        if activity.kind == "runtime.warning" {
            let listed = payload.pointer("/data/tasks").and_then(Value::as_array);
            for task in listed.into_iter().flatten() {
                if let Some(id) = text(task, "task_id") {
                    open.entry(key(id)).or_insert_with(unnamed);
                }
            }
            continue;
        }
        let Some(id) = text(payload, "taskId") else {
            continue;
        };
        let ended = matches!(
            payload["status"].as_str(),
            Some("completed" | "failed" | "killed" | "paused")
        );
        match activity.kind.as_str() {
            "task.started" => {
                let payload = payload.clone();
                open.insert(key(id), Task { turn_id, payload });
            }
            "task.completed" => {
                open.remove(&key(id));
            }
            "task.updated" if ended => {
                open.remove(&key(id));
            }
            "task.updated" if payload["isBackgrounded"] == true => {
                open.entry(key(id)).or_insert_with(unnamed);
            }
            _ => {}
        }
    }
    open
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{
        claude_live::tests::{provider_fixture, Fixture, THREAD},
        dispatch_command, now_iso,
    };
    use super::*;

    fn seeded(status: &str, turn: &str) -> Fixture {
        let f = provider_fixture("codex", "gpt", "#!/bin/sh\n", "approval-required");
        let at = "2026-01-01T00:00:00.000Z";
        {
            let db = f.state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_thread_session(
                THREAD,
                status,
                Some("codex"),
                Some("codex"),
                "approval-required",
                Some("turn-2"),
                Some("quota"),
                at,
            )
            .unwrap();
            for (id, state) in [("turn-1", turn), ("turn-2", turn)] {
                db.upsert_projection_turn(
                    THREAD,
                    id,
                    None,
                    None,
                    state,
                    at,
                    Some(at),
                    None,
                    None,
                    None,
                    None,
                    "[]",
                )
                .unwrap();
            }
            db.upsert_thread_message_full(
                THREAD,
                "m-1",
                Some("turn-2"),
                "assistant",
                "half an ans",
                turn == "running",
                None,
                None,
                None,
                "native",
                None,
                None,
                at,
                at,
            )
            .unwrap();
        }
        f
    }

    fn row(f: &Fixture, kind: &str, payload: Value) {
        emit_activity(&f.state, THREAD, "turn-2", "info", kind, kind, payload);
    }

    #[tokio::test]
    async fn a_killed_server_leaves_nothing_running() {
        let f = seeded("running", "running");
        let runtime = &f.state.turn_runtime;
        let (cancel, _stop) = tokio::sync::oneshot::channel();
        runtime
            .register_active_turn(&f.state, THREAD, "turn-2", cancel, None)
            .await;
        let kind = "file_change_approval";
        let _answer = runtime
            .register_pending_approval(&f.state, THREAD, "turn-2", "apr-1", kind)
            .await;
        let asked = crate::provider_requests::approval_requested("apr-1", kind, None, &json!({}));
        row(&f, "approval.requested", asked);
        row(
            &f,
            "task.started",
            json!({ "taskId": "a", "toolUseId": "tool-a" }),
        );
        row(&f, "task.started", json!({ "taskId": "b" }));
        row(&f, "task.completed", json!({ "taskId": "b" }));
        row(
            &f,
            "task.updated",
            json!({ "taskId": "c", "isBackgrounded": true }),
        );

        settle_previous_process(&f.state).unwrap();
        {
            let db = f.state.db.as_ref().unwrap().lock().unwrap();
            let shell = db.get_thread_shell_json(THREAD).unwrap().unwrap();
            assert_eq!(shell["session"]["status"], "interrupted");
            assert!(shell["session"]["activeTurnId"].is_null());
            assert_eq!(shell["latestTurn"]["state"], "interrupted");
            assert!(shell["latestTurn"]["completedAt"].is_string());
            let messages = db.list_thread_messages_json(THREAD).unwrap();
            assert_eq!(messages[0]["text"], "half an ans");
            assert_eq!(messages[0]["streaming"], false);
            assert!(db.threads_left_running().unwrap().is_empty());
        }
        let resolved = f.payloads("approval.resolved");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0]["requestType"], kind);
        let ended = f.payloads("task.completed");
        assert_eq!(ended.len(), 3);
        assert_eq!(
            ended[1],
            json!({ "taskId": "a", "status": "stopped", "toolUseId": "tool-a" })
        );
        assert_eq!(ended[2]["taskId"], "c");

        // The next start finds nothing more to do.
        let rows = f.events().len();
        settle_previous_process(&f.state).unwrap();
        assert_eq!(f.events().len(), rows);
    }

    #[tokio::test]
    async fn a_handoff_to_a_new_thread_is_complete_and_older_ones_are_completed() {
        let f = seeded("ready", "completed");
        let create = json!({
            "type": "thread.handoff.create", "commandId": "h", "threadId": "t-new",
            "sourceThreadId": THREAD, "projectId": "p-1", "title": "T",
            "modelSelection": { "provider": "codex", "model": "g" },
            "importedMessages": [], "createdAt": now_iso(),
        });
        dispatch_command(f.state.clone(), create).await.unwrap();
        let handoffs = || {
            let db = f.state.db.as_ref().unwrap().lock().unwrap();
            let thread = db.get_thread_shell_json("t-new").unwrap().unwrap();
            let sql = "SELECT payload_json FROM orchestration_events
                       WHERE event_type = 'thread.created' AND stream_id = 't-new'";
            let event: String = db.connection().query_row(sql, [], |row| row.get(0)).unwrap();
            let event: Value = serde_json::from_str(&event).unwrap();
            [thread["handoff"].clone(), event["handoff"].clone()]
        };
        let complete = |handoff: &Value| {
            handoff["sourceThreadId"] == THREAD
                && handoff["importedAt"].is_string()
                && handoff["bootstrapStatus"] == "pending"
        };
        assert!(handoffs().iter().all(complete), "{:?}", handoffs());

        for sql in [
            "UPDATE projection_threads SET handoff_json =
                json_remove(handoff_json, '$.importedAt', '$.bootstrapStatus')
             WHERE thread_id = 't-new'",
            "UPDATE orchestration_events SET payload_json =
                json_remove(payload_json, '$.handoff.importedAt', '$.handoff.bootstrapStatus')
             WHERE event_type = 'thread.created'",
        ] {
            let db = f.state.db.as_ref().unwrap().lock().unwrap();
            db.connection().execute(sql, []).unwrap();
        }
        assert!(!handoffs().iter().any(complete));
        settle_previous_process(&f.state).unwrap();
        assert!(handoffs().iter().all(complete), "{:?}", handoffs());
    }

    #[tokio::test]
    async fn a_session_that_failed_keeps_its_error() {
        let f = seeded("error", "error");
        settle_previous_process(&f.state).unwrap();
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        let shell = db.get_thread_shell_json(THREAD).unwrap().unwrap();
        assert_eq!(shell["session"]["status"], "error");
        assert_eq!(shell["session"]["lastError"], "quota");
        assert!(shell["session"]["activeTurnId"].is_null());
    }

    /// A subagent at work, whose thread id is returned.
    fn subagent(f: &Fixture) -> String {
        let mut agents = super::super::native_subagents::NativeSubagentMaterializer::new(THREAD, "turn-2");
        let child = agents.ensure_child(&f.state, "kid", None, None).unwrap();
        agents.begin(&f.state, "kid", "turn-2");
        assert_eq!(f.state_of(&child), "running/running");
        child
    }

    #[tokio::test]
    async fn a_subagent_runs_as_long_as_its_parent_does() {
        let f = seeded("running", "running");
        let child = subagent(&f);
        assert!(f.state.turn_runtime.occupy(THREAD, "turn-2"));
        let all = HashSet::from([child.clone()]);
        assert!(settle_stuck(&f.state, &all).unwrap().is_empty());
        assert_eq!(f.state_of(&child), "running/running");
        f.state.turn_runtime.release(THREAD, "turn-2");
        let suspects = settle_stuck(&f.state, &HashSet::new()).unwrap();
        assert!(suspects.contains(&child));
        settle_stuck(&f.state, &suspects).unwrap();
        assert_eq!(f.state_of(&child), "interrupted/interrupted");
    }

    #[tokio::test]
    async fn a_subagent_of_the_previous_process_no_longer_runs() {
        let f = seeded("running", "running");
        let child = subagent(&f);
        settle_previous_process(&f.state).unwrap();
        assert_eq!(f.state_of(&child), "interrupted/interrupted");
    }

    #[tokio::test]
    async fn a_thread_that_runs_without_a_turn_is_settled_after_a_second_look() {
        let f = seeded("running", "running");
        assert!(f.state.turn_runtime.occupy(THREAD, "turn-2"));
        assert!(settle_stuck(&f.state, &HashSet::new()).unwrap().is_empty());
        f.state.turn_runtime.release(THREAD, "turn-2");
        let suspects = settle_stuck(&f.state, &HashSet::new()).unwrap();
        assert!(suspects.contains(THREAD));
        assert_eq!(f.payloads("provider.runtime.reconciled").len(), 0);
        assert!(settle_stuck(&f.state, &suspects).unwrap().is_empty());
        let settled = f.payloads("provider.runtime.reconciled");
        assert_eq!(settled[0]["projectedTurnId"], "turn-2");
        assert!(settle_stuck(&f.state, &suspects).unwrap().is_empty());
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        let thread = db.get_thread_shell_json(THREAD).unwrap().unwrap();
        assert_eq!(thread["session"]["status"], "interrupted");
        assert_eq!(thread["latestTurn"]["state"], "interrupted");
    }
}
