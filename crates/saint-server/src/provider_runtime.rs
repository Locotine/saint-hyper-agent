//! Native Rust provider session runtime:
//! - Per-thread turn queue, live steering, interactive approval & user-input broker
//! - ACP stdio JSON-RPC runner (`antigravity`)
//! - Codex `app-server` JSON-RPC stdio client (live streaming, `turn/steer`, `turn/interrupt`,
//!   approvals, user-input, and `account/rateLimits/read`)
//! - Claude process environment sanitization (`claudeProcessEnv.ts` parity)
//! - Non-destructive git turn checkpoints (`refs/saint/checkpoints/<base64url thread>/turn/<n>`)
//! - Fork/Handoff bootstrap context & local CLI project import discovery

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, oneshot, Mutex},
};
use uuid::Uuid;

use crate::provider_requests as requests;
use crate::rpc::orchestration::native_subagents::{
    handle_codex_child_lifecycle, handle_codex_child_notification, ChildConversationStreams, CodexConversationRouter,
    CodexNotificationTarget, NativeSubagentMaterializer,
};
use crate::rpc::orchestration::turn_tasks::{CodexTasks, Outcome, TaskCommand, TaskRequest};
use crate::AppState;

// ---------------------------------------------------------------------------
// Per-Thread Turn Queue, Steer & Interactive Approval/User-Input Runtime
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct QueuedTurnItem {
    pub additional_directories: Vec<String>,
    pub command_id: Option<String>,
    pub message_id: String,
    pub turn_id: String,
    pub model_selection: Value,
    pub runtime_mode: String,
    pub interaction_mode: String,
    pub prompt: String,
    pub image_attachments: Vec<(PathBuf, String)>,
    pub all_attachment_paths: Vec<PathBuf>,
    pub cwd: Option<String>,
    /// Who sent the queued message; its promotion's `thread.turn-start-requested` carries it.
    pub dispatch_origin: Option<String>,
    /// The proposed plan the turn implements.
    pub source_proposed_plan: Option<Value>,
    /// The turn ends only when its background tasks have.
    pub waits_for_tasks: bool,
    /// The agent may read the message in the middle of the turn before it.
    pub joins_live_turn: bool,
}

impl QueuedTurnItem {
    fn settings(&self) -> TurnSettings {
        (
            self.model_selection.clone(),
            self.runtime_mode.clone(),
            self.interaction_mode.clone(),
        )
    }
}

/// The model selection, runtime mode and interaction mode of a turn.
pub type TurnSettings = (Value, String, String);

/// What the user says to a turn that is already running.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveMessage {
    /// Set for a message that waits in the queue until the agent has read it.
    pub waiting_id: Option<String>,
    pub text: String,
    pub images: Vec<(PathBuf, String)>,
}

pub struct ActiveTurnControl {
    pub turn_id: String,
    pub cancel_tx: Option<oneshot::Sender<()>>,
    pub steer_tx: Option<mpsc::UnboundedSender<LiveMessage>>,
    /// Which waiting messages may join the turn. `None` takes none.
    joined_by: Option<TurnSettings>,
    /// The waiting messages the turn was given.
    offered: HashSet<String>,
    tasks_tx: Option<mpsc::UnboundedSender<TaskRequest>>,
    /// Open approvals by id, with their canonical request type.
    approvals: HashMap<String, (oneshot::Sender<String>, &'static str)>,
    user_inputs: HashMap<String, oneshot::Sender<Value>>,
}

#[allow(clippy::too_many_arguments)]
fn record_interaction(
    state: &AppState,
    thread: &str,
    turn: &str,
    kind: &str,
    request: &str,
    status: &str,
    decision: Option<&str>,
    command: Option<&str>,
) -> bool {
    let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) else {
        tracing::error!("Pending request database unavailable");
        return false;
    };
    let saved = db
        .record_interaction(thread, turn, kind, request, status, decision, command)
        .inspect_err(|error| tracing::error!(%error, "Failed to persist pending request"))
        .unwrap_or(false);
    drop(db);
    if saved && matches!(status, "pending" | "responding") {
        crate::rpc::features::track_waiting_run(state, thread, turn);
    }
    saved
}

pub(crate) fn settle_response(
    state: &AppState,
    thread: &str,
    turn: &str,
    kind: &str,
    request: Option<&str>,
    sent: Result<(), String>,
) -> Result<(), String> {
    if let Some(id) = request {
        let saved = record_interaction(
            state,
            thread,
            turn,
            kind,
            id,
            if sent.is_ok() {
                "confirmed"
            } else {
                "uncertain"
            },
            None,
            None,
        );
        if !saved && sent.is_ok() {
            return Err("Failed to confirm provider response".into());
        }
    }
    sent
}

/// Publishes that a request closed without an answer: an approval when it has a request type,
/// else a question.
pub(crate) fn emit_withdrawn(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    request_id: &str,
    request_type: Option<&str>,
) {
    let (tone, kind, summary, payload) = match request_type {
        Some(request_type) => (
            "approval",
            "approval.resolved",
            "Approval resolved",
            requests::approval_resolved(request_id, request_type, "cancel"),
        ),
        None => (
            "info",
            "user-input.resolved",
            "User input submitted",
            requests::user_input_resolved(request_id, &json!({})),
        ),
    };
    crate::rpc::orchestration::emit_activity(
        state, thread_id, turn_id, tone, kind, summary, payload,
    );
}

impl ActiveTurnControl {
    fn close_pending(mut self, state: &AppState, thread_id: &str) {
        if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
            if let Err(error) = db.close_interactions(Some((thread_id, &self.turn_id))) {
                tracing::error!(%error, "Failed to close pending interactions");
            }
        }
        // Nobody can answer these any more, so their cards have to close.
        for (request_id, (tx, request_type)) in self.approvals.drain() {
            emit_withdrawn(state, thread_id, &self.turn_id, &request_id, Some(request_type));
            let _ = tx.send("cancel".to_string());
        }
        for (request_id, _) in self.user_inputs.drain() {
            emit_withdrawn(state, thread_id, &self.turn_id, &request_id, None);
        }
    }
}

#[derive(Default)]
pub struct ThreadTurnRuntime {
    active_turns: Mutex<HashMap<String, ActiveTurnControl>>,
    queued_turns: Mutex<HashMap<String, VecDeque<QueuedTurnItem>>>,
    /// The turn each thread is busy with, from before its provider starts until its results are
    /// saved. `active_turns` covers only the time in which the provider can be reached.
    occupied: std::sync::Mutex<HashMap<String, String>>,
    /// The turns that have a thread but no provider yet, and whether Stop came meanwhile.
    starting: std::sync::Mutex<HashMap<String, (String, bool)>>,
    /// Codex threads whose user allowed commands and file changes for the session: the runtime
    /// mode it was allowed in and when it was last used. Codex runs one process per turn, so
    /// its own memory of the answer ends with the turn.
    session_grants: std::sync::Mutex<HashMap<String, (String, std::time::Instant)>>,
    /// Threads whose agent has background tasks at work between two turns.
    background: std::sync::Mutex<HashSet<String>>,
    /// Turns with an answer that could not be written to the database, and why.
    unsaved_answers: std::sync::Mutex<HashMap<String, String>>,
}

/// How long an unused session-wide approval lasts, like an idle provider session.
const SESSION_GRANT_IDLE: Duration = Duration::from_secs(30 * 60);

/// Result of offering a steer message to the active turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerAttempt {
    /// Written to the live turn; the provider applies it without a restart.
    Delivered,
    /// The turn finished answering and is shutting down; queue the message behind it.
    TurnClosing,
    /// The active turn cannot take live input.
    Unsupported,
}

/// Dropped messages must not come back with the next server.
fn forget_waiting(state: &AppState, thread_id: &str, message_id: Option<&str>) {
    let Some(db) = &state.db else { return };
    let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Err(error) = db.cancel_waiting_messages(thread_id, message_id) {
        tracing::warn!(%error, thread_id, "Could not drop the waiting messages");
    }
}

impl ThreadTurnRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    fn grant_session(&self, thread_id: &str, runtime_mode: &str) {
        if let Ok(mut grants) = self.session_grants.lock() {
            let grant = (runtime_mode.to_string(), std::time::Instant::now());
            grants.insert(thread_id.to_string(), grant);
        }
    }

    /// Whether the session-wide approval still holds. Another runtime mode ends it.
    fn use_session_grant(&self, thread_id: &str, runtime_mode: &str) -> bool {
        let Ok(mut grants) = self.session_grants.lock() else {
            return false;
        };
        let Some((mode, used)) = grants.get_mut(thread_id) else {
            return false;
        };
        let holds = mode == runtime_mode && used.elapsed() < SESSION_GRANT_IDLE;
        if holds {
            *used = std::time::Instant::now();
        } else {
            grants.remove(thread_id);
        }
        holds
    }

    pub(crate) fn revoke_session_grant(&self, thread_id: &str) {
        if let Ok(mut grants) = self.session_grants.lock() {
            grants.remove(thread_id);
        }
    }

    pub(crate) async fn active_thread_ids(&self) -> std::collections::HashSet<String> {
        self.active_turns.lock().await.keys().cloned().collect()
    }

    /// The threads that work without a turn.
    pub(crate) fn background_thread_ids(&self) -> HashSet<String> {
        let background = self.background.lock();
        background.unwrap_or_else(|held| held.into_inner()).clone()
    }

    pub(crate) fn works_in_background(&self, thread_id: &str) -> bool {
        self.background_thread_ids().contains(thread_id)
    }

    pub(crate) async fn set_background(&self, state: &AppState, thread_id: &str, works: bool) {
        // Held, so a turn that ends meanwhile sees the change.
        let turns = self.active_turns.lock().await;
        let busy = {
            let background = self.background.lock();
            let mut background = background.unwrap_or_else(|held| held.into_inner());
            if works {
                background.insert(thread_id.to_string());
            } else {
                background.remove(thread_id);
            }
            !background.is_empty()
        };
        state.keep_awake.set_busy(busy || !turns.is_empty());
    }

    pub async fn has_active_turn(&self, thread_id: &str) -> bool {
        self.active_turns.lock().await.contains_key(thread_id)
    }

    pub async fn active_turn_id(&self, thread_id: &str) -> Option<String> {
        self.active_turns
            .lock()
            .await
            .get(thread_id)
            .map(|turn| turn.turn_id.clone())
    }

    pub async fn register_active_turn(
        &self,
        state: &AppState,
        thread_id: &str,
        turn_id: &str,
        cancel_tx: oneshot::Sender<()>,
        steer_tx: Option<mpsc::UnboundedSender<LiveMessage>>,
    ) {
        let mut guard = self.active_turns.lock().await;
        let starting = self.starting_turns().remove(thread_id);
        if starting.is_some_and(|(turn, stopped)| stopped && turn == turn_id) {
            let _ = cancel_tx.send(());
            return;
        }
        if let Some(mut prev) = guard.insert(
            thread_id.to_string(),
            ActiveTurnControl {
                turn_id: turn_id.to_string(),
                cancel_tx: Some(cancel_tx),
                steer_tx,
                joined_by: None,
                offered: HashSet::new(),
                tasks_tx: None,
                approvals: HashMap::new(),
                user_inputs: HashMap::new(),
            },
        ) {
            if let Some(tx) = prev.cancel_tx.take() {
                let _ = tx.send(());
            }
            prev.close_pending(state, thread_id);
        }
        state.keep_awake.set_busy(true);
    }

    pub async fn has_queued_turns(&self, thread_id: &str) -> bool {
        self.queued_turns
            .lock()
            .await
            .get(thread_id)
            .is_some_and(|d| !d.is_empty())
    }

    /// For a provider that learns only later whether it takes messages during a turn.
    pub(crate) async fn set_steer_sender(
        &self,
        state: &AppState,
        thread_id: &str,
        turn_id: &str,
        steer_tx: mpsc::UnboundedSender<LiveMessage>,
    ) {
        {
            let mut turns = self.active_turns.lock().await;
            if let Some(turn) = turns.get_mut(thread_id).filter(|t| t.turn_id == turn_id) {
                turn.steer_tx = Some(steer_tx);
            }
        }
        self.offer_waiting(state, thread_id).await;
    }

    /// Lets waiting messages with the same settings join the turn.
    pub(crate) async fn let_waiting_join(
        &self,
        state: &AppState,
        thread_id: &str,
        turn_id: &str,
        settings: TurnSettings,
    ) {
        {
            let mut turns = self.active_turns.lock().await;
            if let Some(turn) = turns.get_mut(thread_id).filter(|t| t.turn_id == turn_id) {
                turn.joined_by = Some(settings);
            }
        }
        self.offer_waiting(state, thread_id).await;
    }

    /// Gives the running turn the messages that wait. Each stays in the queue until the agent has
    /// read it, so one it never reads gets a turn of its own. They keep their order: nothing
    /// overtakes a message that needs its own turn.
    pub(crate) async fn offer_waiting(&self, state: &AppState, thread_id: &str) {
        let mut turns = self.active_turns.lock().await;
        let Some(turn) = turns.get_mut(thread_id) else { return };
        let (Some(tx), Some(settings)) = (&turn.steer_tx, &turn.joined_by) else {
            return;
        };
        let queue = self.queued_turns.lock().await;
        for item in queue.get(thread_id).into_iter().flatten() {
            if !item.joins_live_turn || item.settings() != *settings {
                return;
            }
            if turn.offered.contains(&item.message_id) {
                continue;
            }
            let prompt = item.prompt.clone();
            let message = LiveMessage {
                waiting_id: Some(item.message_id.clone()),
                text: crate::rpc::orchestration::goals::with_goal(state, thread_id, prompt),
                images: item.image_attachments.clone(),
            };
            if tx.send(message).is_err() {
                return;
            }
            turn.offered.insert(item.message_id.clone());
        }
    }

    /// Takes a message out of the queue. `None` when it does not wait any more.
    pub(crate) async fn take_waiting(
        &self,
        thread_id: &str,
        message_id: &str,
    ) -> Option<QueuedTurnItem> {
        let mut queues = self.queued_turns.lock().await;
        let queue = queues.get_mut(thread_id)?;
        let at = queue.iter().position(|item| item.message_id == message_id)?;
        let item = queue.remove(at);
        if queue.is_empty() {
            queues.remove(thread_id);
        }
        item
    }

    /// Makes a waiting message the next one. False when it does not wait any more.
    pub(crate) async fn bring_forward(&self, thread_id: &str, message_id: &str) -> bool {
        let mut queues = self.queued_turns.lock().await;
        let Some(queue) = queues.get_mut(thread_id) else {
            return false;
        };
        let Some(at) = queue.iter().position(|item| item.message_id == message_id) else {
            return false;
        };
        if let Some(item) = queue.remove(at) {
            queue.push_front(item);
        }
        true
    }

    /// Lets the turn take commands for single tasks.
    pub(crate) async fn accept_tasks(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> mpsc::UnboundedReceiver<TaskRequest> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut turns = self.active_turns.lock().await;
        if let Some(turn) = turns.get_mut(thread_id).filter(|t| t.turn_id == turn_id) {
            turn.tasks_tx = Some(tx);
        }
        rx
    }

    /// Hands a command to the thread's turn. `None` when no turn takes one.
    pub(crate) async fn control_task(
        &self,
        thread_id: &str,
        command: TaskCommand,
    ) -> Option<oneshot::Receiver<Outcome>> {
        let turns = self.active_turns.lock().await;
        let tasks = turns.get(thread_id)?.tasks_tx.as_ref()?;
        let (reply, answer) = oneshot::channel();
        tasks.send(TaskRequest { command, reply }).ok()?;
        Some(answer)
    }

    pub async fn try_steer_active_turn(
        &self,
        thread_id: &str,
        message: LiveMessage,
    ) -> SteerAttempt {
        let guard = self.active_turns.lock().await;
        match guard.get(thread_id).and_then(|ctrl| ctrl.steer_tx.as_ref()) {
            Some(tx) if tx.send(message).is_ok() => SteerAttempt::Delivered,
            // The turn already produced its final answer and closed its input.
            Some(_) => SteerAttempt::TurnClosing,
            None => SteerAttempt::Unsupported,
        }
    }

    pub async fn finish_active_turn(&self, state: &AppState, thread_id: &str, turn_id: &str) {
        let mut turns = self.active_turns.lock().await;
        if turns
            .get(thread_id)
            .is_some_and(|turn| turn.turn_id == turn_id)
        {
            if let Some(turn) = turns.remove(thread_id) {
                turn.close_pending(state, thread_id);
                state
                    .keep_awake
                    .set_busy(!turns.is_empty() || !self.background_thread_ids().is_empty());
            }
        }
    }

    pub async fn cancel_matching_turn(
        &self,
        state: &AppState,
        thread_id: &str,
        expected: Option<&str>,
    ) -> bool {
        let mut turns = self.active_turns.lock().await;
        if expected.is_some() && turns.get(thread_id).map(|turn| turn.turn_id.as_str()) != expected
        {
            return false;
        }
        let Some(mut turn) = turns.remove(thread_id) else {
            // It stops as soon as it registers.
            let mut starting = self.starting_turns();
            return starting.get_mut(thread_id).is_some_and(|turn| {
                turn.1 = true;
                true
            });
        };
        if let Some(tx) = turn.cancel_tx.take() {
            let _ = tx.send(());
        }
        turn.close_pending(state, thread_id);
        state
            .keep_awake
            .set_busy(!turns.is_empty() || !self.background_thread_ids().is_empty());
        true
    }

    fn occupants(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.occupied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn starting_turns(&self) -> std::sync::MutexGuard<'_, HashMap<String, (String, bool)>> {
        self.starting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Takes the thread for a turn. False while another turn starts, runs or settles.
    pub(crate) fn occupy(&self, thread_id: &str, turn_id: &str) -> bool {
        let mut occupied = self.occupants();
        let free = !occupied.contains_key(thread_id);
        if free {
            occupied.insert(thread_id.to_string(), turn_id.to_string());
        }
        free
    }

    /// Remembers that a part of the turn's answer was not saved, so the turn cannot end well.
    pub(crate) fn note_unsaved_answer(&self, turn_id: &str, error: String) {
        let mut unsaved = self
            .unsaved_answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        unsaved.entry(turn_id.to_string()).or_insert(error);
    }

    pub(crate) fn take_unsaved_answer(&self, turn_id: &str) -> Option<String> {
        self.unsaved_answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(turn_id)
    }
    pub(crate) fn has_occupied_threads(&self) -> bool {
        !self.occupants().is_empty()
    }

    pub(crate) fn is_occupied(&self, thread_id: &str) -> bool {
        self.occupants().contains_key(thread_id)
    }

    /// Hands the thread to a turn that starts now.
    pub(crate) fn hand_over(&self, thread_id: &str, turn_id: &str) {
        self.occupants()
            .insert(thread_id.to_string(), turn_id.to_string());
        let mut starting = self.starting_turns();
        // The turn itself does this again, after a Stop may have come.
        let known = starting.get(thread_id).is_some_and(|(turn, _)| turn == turn_id);
        if !known {
            starting.insert(thread_id.to_string(), (turn_id.to_string(), false));
        }
    }

    pub(crate) fn release(&self, thread_id: &str, turn_id: &str) {
        let mut occupied = self.occupants();
        if occupied.get(thread_id).is_some_and(|turn| turn == turn_id) {
            occupied.remove(thread_id);
        }
        let mut starting = self.starting_turns();
        if starting.get(thread_id).is_some_and(|(turn, _)| turn == turn_id) {
            starting.remove(thread_id);
        }
    }

    /// The queued turn that follows `turn_id`, which keeps the thread. Without one the thread is
    /// free. A message queued in between is still found.
    pub(crate) async fn next_turn(&self, thread_id: &str, turn_id: &str) -> Option<QueuedTurnItem> {
        loop {
            if self.occupants().get(thread_id).map(String::as_str) != Some(turn_id) {
                return None;
            }
            if let Some(turn) = self.pop_next_queued_turn(thread_id).await {
                return Some(turn);
            }
            self.release(thread_id, turn_id);
            if !self.has_queued_turns(thread_id).await || !self.occupy(thread_id, turn_id) {
                return None;
            }
        }
    }

    pub(crate) async fn queued_turn_count(&self, thread_id: &str) -> usize {
        let queue = self.queued_turns.lock().await;
        queue.get(thread_id).map_or(0, VecDeque::len)
    }

    pub async fn enqueue_turn(&self, thread_id: &str, item: QueuedTurnItem) -> usize {
        let mut q = self.queued_turns.lock().await;
        let deque = q.entry(thread_id.to_string()).or_default();
        deque.push_back(item);
        deque.len()
    }

    pub async fn pop_next_queued_turn(&self, thread_id: &str) -> Option<QueuedTurnItem> {
        let mut q = self.queued_turns.lock().await;
        let item = q.get_mut(thread_id).and_then(VecDeque::pop_front);
        if q.get(thread_id).is_some_and(VecDeque::is_empty) {
            q.remove(thread_id);
        }
        item
    }

    pub async fn remove_queued_message(&self, state: &AppState, thread_id: &str, message_id: &str) {
        forget_waiting(state, thread_id, Some(message_id));
        let mut q = self.queued_turns.lock().await;
        if let Some(items) = q.get_mut(thread_id) {
            items.retain(|item| item.message_id != message_id);
            if items.is_empty() {
                q.remove(thread_id);
            }
        }
    }

    /// Drops everything that waits and returns it.
    pub async fn clear_queued_turns(
        &self,
        state: &AppState,
        thread_id: &str,
    ) -> VecDeque<QueuedTurnItem> {
        forget_waiting(state, thread_id, None);
        let dropped = self.queued_turns.lock().await.remove(thread_id);
        dropped.unwrap_or_default()
    }

    pub async fn register_pending_approval(
        &self,
        state: &AppState,
        thread_id: &str,
        turn_id: &str,
        request_id: &str,
        request_type: &'static str,
    ) -> Option<oneshot::Receiver<String>> {
        let mut turns = self.active_turns.lock().await;
        let turn = turns
            .get_mut(thread_id)
            .filter(|turn| turn.turn_id == turn_id)?;
        if !record_interaction(
            state, thread_id, turn_id, "approval", request_id, "pending", None, None,
        ) {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        turn.approvals
            .insert(request_id.to_string(), (tx, request_type));
        Some(rx)
    }

    pub async fn resolve_pending_approval(
        &self,
        state: &AppState,
        thread_id: &str,
        request_id: &str,
        decision: &str,
        command: Option<&str>,
    ) -> bool {
        let mut turns = self.active_turns.lock().await;
        let Some(turn) = turns.get_mut(thread_id) else {
            return false;
        };
        let std::collections::hash_map::Entry::Occupied(entry) =
            turn.approvals.entry(request_id.to_string())
        else {
            return false;
        };
        if !record_interaction(
            state,
            thread_id,
            &turn.turn_id,
            "approval",
            request_id,
            "responding",
            Some(decision),
            command,
        ) {
            return false;
        }
        if entry.remove().0.send(decision.to_string()).is_err() {
            record_interaction(
                state,
                thread_id,
                &turn.turn_id,
                "approval",
                request_id,
                "uncertain",
                None,
                None,
            );
            return false;
        }
        true
    }

    /// Closes a request its provider no longer wants answered.
    pub(crate) async fn withdraw_pending(
        &self,
        state: &AppState,
        thread_id: &str,
        request_id: &str,
    ) {
        let mut turns = self.active_turns.lock().await;
        let Some(turn) = turns.get_mut(thread_id) else {
            return;
        };
        let request_type = turn.approvals.remove(request_id).map(|(_, kind)| kind);
        if request_type.is_none() && turn.user_inputs.remove(request_id).is_none() {
            return;
        }
        let kind = if request_type.is_some() {
            "approval"
        } else {
            "userInput"
        };
        let decision = request_type.map(|_| "cancel");
        for (status, decision) in [("responding", decision), ("confirmed", None)] {
            record_interaction(
                state, thread_id, &turn.turn_id, kind, request_id, status, decision, None,
            );
        }
        emit_withdrawn(state, thread_id, &turn.turn_id, request_id, request_type);
    }

    pub async fn register_pending_user_input(
        &self,
        state: &AppState,
        thread_id: &str,
        turn_id: &str,
        request_id: &str,
    ) -> Option<oneshot::Receiver<Value>> {
        let mut turns = self.active_turns.lock().await;
        let turn = turns
            .get_mut(thread_id)
            .filter(|turn| turn.turn_id == turn_id)?;
        if !record_interaction(
            state,
            thread_id,
            turn_id,
            "userInput",
            request_id,
            "pending",
            None,
            None,
        ) {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        turn.user_inputs.insert(request_id.to_string(), tx);
        Some(rx)
    }

    pub async fn resolve_pending_user_input(
        &self,
        state: &AppState,
        thread_id: &str,
        request_id: &str,
        answers: Value,
        command: Option<&str>,
    ) -> bool {
        let mut turns = self.active_turns.lock().await;
        let Some(turn) = turns.get_mut(thread_id) else {
            return false;
        };
        let std::collections::hash_map::Entry::Occupied(entry) =
            turn.user_inputs.entry(request_id.to_string())
        else {
            return false;
        };
        if !record_interaction(
            state,
            thread_id,
            &turn.turn_id,
            "userInput",
            request_id,
            "responding",
            None,
            command,
        ) {
            return false;
        }
        if entry.remove().send(answers).is_err() {
            record_interaction(
                state,
                thread_id,
                &turn.turn_id,
                "userInput",
                request_id,
                "uncertain",
                None,
                None,
            );
            return false;
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Claude Process Environment Sanitization (`claudeProcessEnv.ts` parity)
// ---------------------------------------------------------------------------

pub(crate) const CLAUDE_DIRECT_CREDENTIAL_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

pub(crate) const CLAUDE_EXTERNAL_AUTH_ENV_KEYS: &[&str] = &[
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_FOUNDRY_RESOURCE",
];

pub fn has_usable_claude_cli_credentials(
    home_dir: &Path,
    config_dir_override: Option<&Path>,
) -> bool {
    let mut candidates = Vec::new();
    if let Some(dir) = config_dir_override {
        candidates.push(dir.join(".credentials.json"));
    }
    if let Ok(env_cfg) = std::env::var("CLAUDE_CONFIG_DIR") {
        let trimmed = env_cfg.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed).join(".credentials.json"));
        }
    }
    candidates.push(home_dir.join(".claude").join(".credentials.json"));
    candidates
        .iter()
        .any(|path| claude_credentials_are_usable(path))
}

/// Whether a Claude `.credentials.json` holds a login that still works or can renew itself.
pub fn claude_credentials_are_usable(path: &Path) -> bool {
    let Some(credentials) = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    else {
        return false;
    };
    let oauth = &credentials["claudeAiOauth"];
    let has = |key: &str| oauth[key].as_str().is_some_and(|s| !s.trim().is_empty());
    let expired = oauth["expiresAt"]
        .as_i64()
        .is_some_and(|at| at <= chrono::Utc::now().timestamp_millis());
    has("refreshToken") || (has("accessToken") && !expired)
}

/// Applies `claudeProcessEnv.ts` rules to a `Command`:
/// - Drops stale `ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN` / `CLAUDE_CODE_OAUTH_TOKEN`
///   when valid local `.credentials.json` OAuth exists and no external auth env is set,
///   unless explicitly preserved via instance `environment`.
/// - Enforces authoritative `CLAUDE_CODE_ARTIFACT` setting.
pub fn apply_claude_process_env(
    cmd: &mut Command,
    home_dir: &Path,
    config_dir_override: Option<&Path>,
    instance_env: &[(String, String)],
    enable_artifacts: bool,
) {
    let account_sets = |key: &str| {
        instance_env
            .iter()
            .any(|(name, value)| name == key && !value.trim().is_empty())
    };
    if let Some(dir) = config_dir_override {
        // An account with a folder of its own never uses what Saint was started with.
        cmd.env("CLAUDE_CONFIG_DIR", dir);
        for name in crate::provider_accounts::ambient_sign_in("claudeAgent") {
            if name != "CLAUDE_CONFIG_DIR" && !account_sets(&name) {
                cmd.env_remove(name);
            }
        }
    }
    let external_auth = CLAUDE_EXTERNAL_AUTH_ENV_KEYS.iter().any(|k| {
        std::env::var(k).ok().is_some_and(|v| !v.trim().is_empty()) || account_sets(k)
    });

    if !external_auth && has_usable_claude_cli_credentials(home_dir, config_dir_override) {
        for key in CLAUDE_DIRECT_CREDENTIAL_ENV_KEYS {
            if !account_sets(key) {
                cmd.env_remove(key);
            }
        }
    }

    if enable_artifacts {
        cmd.env("CLAUDE_CODE_ARTIFACT", "1");
    } else {
        cmd.env_remove("CLAUDE_CODE_ARTIFACT");
    }
}

// ---------------------------------------------------------------------------
// Fork / Handoff Bootstrap Context & Prompt Enrichment
// ---------------------------------------------------------------------------

pub const FORK_CONTINUE_MARKER: &str = "Saint Fork & Continue";

fn clip_str(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    let truncated: String = chars[..max_chars.saturating_sub(1)].iter().collect();
    format!("{}…", truncated.trim_end())
}

pub fn build_handoff_bootstrap_context(
    title: &str,
    reason: &str,
    messages: &[Value],
) -> Option<String> {
    let relevant: Vec<(&str, &str)> = messages
        .iter()
        .filter_map(|m| {
            let role = m.get("role").and_then(Value::as_str)?;
            let text = m.get("text").and_then(Value::as_str)?.trim();
            if text.is_empty() || !matches!(role, "user" | "assistant") {
                return None;
            }
            Some((role, text))
        })
        .collect();
    if relevant.is_empty() {
        return None;
    }

    let mut sections: Vec<String> = Vec::new();
    sections.push(format!(
        "{FORK_CONTINUE_MARKER}: continuing thread \"{title}\" ({reason}). Prior session history follows for context:"
    ));
    let tail_start = relevant.len().saturating_sub(12);
    for (role, text) in &relevant[tail_start..] {
        let label = if *role == "user" { "User" } else { "Assistant" };
        sections.push(format!("[{label}]\n{}", clip_str(text, 2_000)));
    }
    Some(sections.join("\n\n"))
}

pub fn enrich_prompt_with_skills_mentions_and_mode(
    base_prompt: &str,
    skills: &[Value],
    mentions: &[Value],
    interaction_mode: &str,
    cwd: Option<&str>,
) -> String {
    let mut parts: Vec<String> = Vec::new();

    // Inject skill references/contents when explicitly attached.
    if !skills.is_empty() {
        let mut skill_blocks: Vec<String> = Vec::new();
        for skill in skills {
            let name = skill
                .get("name")
                .or_else(|| skill.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("skill");
            let path_opt = skill.get("path").and_then(Value::as_str);
            let inline = skill
                .get("content")
                .or_else(|| skill.get("instructions"))
                .and_then(Value::as_str);
            if let Some(body) = inline.filter(|s| !s.trim().is_empty()) {
                skill_blocks.push(format!("<skill name=\"{name}\">\n{body}\n</skill>"));
            } else if let Some(p) = path_opt {
                if let Ok(body) = std::fs::read_to_string(p) {
                    skill_blocks.push(format!(
                        "<skill name=\"{name}\" path=\"{p}\">\n{}\n</skill>",
                        clip_str(&body, 16_000)
                    ));
                } else {
                    skill_blocks.push(format!("<skill name=\"{name}\" path=\"{p}\" />"));
                }
            } else {
                skill_blocks.push(format!("<skill name=\"{name}\" />"));
            }
        }
        if !skill_blocks.is_empty() {
            parts.push(skill_blocks.join("\n"));
        }
    }

    // Inject @mentions (file, thread, connector, etc.).
    if !mentions.is_empty() {
        let mut mention_lines: Vec<String> = Vec::new();
        for m in mentions {
            let kind = m
                .get("kind")
                .or_else(|| m.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("reference");
            let label = m
                .get("label")
                .or_else(|| m.get("name"))
                .or_else(|| m.get("path"))
                .or_else(|| m.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let path = m.get("path").and_then(Value::as_str);
            if let Some(p) = path {
                let resolved = cwd
                    .map(|c| Path::new(c).join(p))
                    .filter(|cand| cand.exists())
                    .map(|cand| cand.display().to_string())
                    .unwrap_or_else(|| p.to_string());
                mention_lines.push(format!("- [{kind}] {label} ({resolved})"));
            } else if !label.is_empty() {
                mention_lines.push(format!("- [{kind}] {label}"));
            }
        }
        if !mention_lines.is_empty() {
            parts.push(format!(
                "<mentions>\n{}\n</mentions>",
                mention_lines.join("\n")
            ));
        }
    }

    if interaction_mode == "debug" {
        parts.push(
            "<mode>debug: Focus on root-cause diagnosis, reproduce/verify claims with evidence before patching, and report concrete findings.</mode>".to_string(),
        );
    }

    if !base_prompt.is_empty() {
        parts.push(base_prompt.to_string());
    }

    parts.join("\n\n")
}

// ---------------------------------------------------------------------------
// Shared Subprocess Helper (Windows CREATE_NO_WINDOW + .cmd/.bat support)
// ---------------------------------------------------------------------------

/// Removes the server's own launcher environment (auth/shutdown tokens, desktop sidecar
/// switches, ports) from a child that runs agent or user code. Callers add back the
/// per-turn variables a provider needs (Fast Tools MCP, GitLab shim) explicitly.
pub fn strip_inherited_saint_env(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(saint_terminal::should_strip_env_key)
        {
            cmd.env_remove(&key);
        }
    }
}

/// Starts a provider CLI, at the priority chosen in the settings.
pub(crate) fn spawn_agent(
    state: &AppState,
    cmd: &mut Command,
) -> std::io::Result<(tokio::process::Child, saint_providers::process_tree::ChildTree)> {
    let settings = crate::rpc::server_and_provider::load_settings(state);
    let lower = settings["lowerProviderProcessPriority"] != false;
    saint_providers::process_tree::spawn_agent(cmd, lower)
}

pub fn build_spawn_command(bin_path: &Path) -> Command {
    // Rust quotes batch paths and arguments together for cmd.exe, including spaces and JSON.
    let mut cmd = Command::new(bin_path);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    strip_inherited_saint_env(&mut cmd);
    if let Some(list) = loopback_no_proxy(|name| std::env::var(name).ok()) {
        cmd.env("NO_PROXY", &list).env("no_proxy", list);
    }
    cmd
}

/// `NO_PROXY` with this computer in it, when the environment has a proxy: an agent reaches Saint's
/// tools on a local port, which no proxy can. `None` when nothing has to change.
fn loopback_no_proxy(read: impl Fn(&str) -> Option<String>) -> Option<String> {
    let value = |names: &[&str]| {
        let found = names.iter().filter_map(|name| read(name));
        found.map(|v| v.trim().to_string()).find(|v| !v.is_empty())
    };
    value(&[
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ])?;
    let current = value(&["NO_PROXY", "no_proxy"]).unwrap_or_default();
    let has = |host: &str| {
        current
            .split(',')
            .any(|entry| matches!(entry.trim(), "*") || entry.trim() == host)
    };
    let missing: Vec<&str> = ["127.0.0.1", "localhost"]
        .into_iter()
        .filter(|h| !has(h))
        .collect();
    if missing.is_empty() {
        return None;
    }
    let kept = (!current.is_empty()).then_some(current.as_str());
    Some(
        kept.into_iter()
            .chain(missing)
            .collect::<Vec<_>>()
            .join(","),
    )
}

#[cfg(test)]
mod proxy_tests {
    use super::loopback_no_proxy;

    #[test]
    fn a_proxy_never_stands_between_an_agent_and_saints_tools() {
        let with = |vars: &'static [(&str, &str)]| {
            loopback_no_proxy(|name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            })
        };
        assert_eq!(with(&[("NO_PROXY", "corp")]), None);
        assert_eq!(
            with(&[("https_proxy", "http://proxy:3128")]).as_deref(),
            Some("127.0.0.1,localhost")
        );
        assert_eq!(
            with(&[
                ("HTTP_PROXY", "http://proxy"),
                ("NO_PROXY", "corp, localhost")
            ])
            .as_deref(),
            Some("corp, localhost,127.0.0.1")
        );
        assert_eq!(
            with(&[("HTTP_PROXY", "http://proxy"), ("no_proxy", "*")]),
            None
        );
    }
}

// ---------------------------------------------------------------------------
// Reasoning (thinking) rows
// ---------------------------------------------------------------------------

/// Thinking is published as one stable `task.progress` row per reasoning block, updated in
/// place while it streams. The web renders rows labeled "Reasoning trace" that carry a
/// `data.toolCallId` as a reasoning block; per-token rows with any other label are not.
pub const REASONING_ACTIVITY_TONE: &str = "tool";
pub const REASONING_ACTIVITY_KIND: &str = "task.progress";
pub const REASONING_ACTIVITY_SUMMARY: &str = "Reasoning trace";
const REASONING_PREVIEW_INTERVAL: Duration = Duration::from_millis(250);
const MAX_REASONING_DETAIL_CHARS: usize = 8_000;

#[derive(Debug, Clone, PartialEq)]
pub struct ReasoningActivity {
    pub id: String,
    pub created_at: String,
    pub payload: Value,
}

struct ActiveReasoningBlock {
    item_id: String,
    created_at: String,
    text: String,
    last_emit: Option<std::time::Instant>,
}

/// Coalesces streamed thinking chunks for one turn into stable reasoning rows.
pub struct ReasoningTracker {
    thread_id: String,
    turn_id: String,
    next_index: u32,
    active: Option<ActiveReasoningBlock>,
}

/// Returns the text when it has visible content once HTML comments are removed.
fn readable_reasoning_detail(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let mut rest = trimmed;
    let mut visible = false;
    while !rest.is_empty() {
        match rest.find("<!--") {
            Some(start) => {
                if !rest[..start].trim().is_empty() {
                    visible = true;
                    break;
                }
                match rest[start + 4..].find("-->") {
                    Some(end) => rest = &rest[start + 4 + end + 3..],
                    None => {
                        visible = true;
                        break;
                    }
                }
            }
            None => {
                visible = !rest.trim().is_empty();
                break;
            }
        }
    }
    visible.then_some(trimmed)
}

fn truncate_reasoning_detail(text: &str) -> String {
    if text.chars().count() <= MAX_REASONING_DETAIL_CHARS {
        return text.to_string();
    }
    let mut out: String = text.chars().take(MAX_REASONING_DETAIL_CHARS - 3).collect();
    out.push_str("...");
    out
}

impl ReasoningTracker {
    pub fn new(thread_id: &str, turn_id: &str) -> Self {
        Self {
            thread_id: thread_id.to_string(),
            turn_id: turn_id.to_string(),
            next_index: 0,
            active: None,
        }
    }

    fn row(&self, block: &ActiveReasoningBlock, status: &str) -> Option<ReasoningActivity> {
        let detail = readable_reasoning_detail(&block.text)?;
        Some(ReasoningActivity {
            id: format!("provider-reasoning:{}:{}", self.thread_id, block.item_id),
            created_at: block.created_at.clone(),
            payload: json!({
                "status": status,
                "detail": truncate_reasoning_detail(detail),
                "data": { "toolCallId": block.item_id },
            }),
        })
    }

    /// Appends a thinking chunk, opening a block when none is active. Returns an in-progress
    /// row at most every 250ms; the settled row always carries the full text.
    pub fn push(
        &mut self,
        chunk: &str,
        created_at: &str,
        now: std::time::Instant,
    ) -> Option<ReasoningActivity> {
        if chunk.is_empty() {
            return None;
        }
        if self.active.is_none() {
            self.next_index += 1;
            self.active = Some(ActiveReasoningBlock {
                item_id: format!("{}:reasoning-{}", self.turn_id, self.next_index),
                created_at: created_at.to_string(),
                text: String::new(),
                last_emit: None,
            });
        }
        let block = self.active.as_mut()?;
        block.text.push_str(chunk);
        let due = match block.last_emit {
            Some(last) => now.duration_since(last) >= REASONING_PREVIEW_INTERVAL,
            None => true,
        };
        if !due {
            return None;
        }
        let block = self.active.as_ref()?;
        let row = self.row(block, "inProgress")?;
        if let Some(block) = self.active.as_mut() {
            block.last_emit = Some(now);
        }
        Some(row)
    }

    /// Closes the active block with `status` (`completed` or `failed`).
    pub fn settle(&mut self, status: &str) -> Option<ReasoningActivity> {
        let block = self.active.take()?;
        self.row(&block, status)
    }
}

// ---------------------------------------------------------------------------
// Assistant text segments
// ---------------------------------------------------------------------------

/// A turn's assistant text is split into one message per segment: text that follows tool
/// calls or thinking starts a new message placed after those rows, instead of being glued
/// onto the previous text without a break.
pub struct AssistantSegment {
    pub msg_id: String,
    pub created_at: String,
    /// True once an earlier segment of this turn was finalized as its own message.
    pub sealed_any: bool,
    break_pending: bool,
}

/// A finished segment to persist as a complete (non-streaming) assistant message.
#[derive(Debug, PartialEq)]
pub struct SealedSegment {
    pub msg_id: String,
    pub created_at: String,
    pub text: String,
}

impl AssistantSegment {
    pub fn new(msg_id: &str, created_at: &str) -> Self {
        Self {
            msg_id: msg_id.to_string(),
            created_at: created_at.to_string(),
            sealed_any: false,
            break_pending: false,
        }
    }

    /// Non-text output (a tool call or thinking) happened; the next text starts a new message.
    pub fn mark_break(&mut self) {
        self.break_pending = true;
    }

    /// Call before appending a text chunk. Returns the previous segment when it must be
    /// finalized first, and stamps a new segment with `now` so it sorts after earlier rows.
    pub fn before_text(&mut self, accumulated: &mut String, now: &str) -> Option<SealedSegment> {
        let mut sealed = None;
        if self.break_pending && !accumulated.is_empty() {
            sealed = Some(SealedSegment {
                msg_id: std::mem::replace(&mut self.msg_id, format!("msg-{}", Uuid::new_v4())),
                created_at: self.created_at.clone(),
                text: std::mem::take(accumulated),
            });
            self.sealed_any = true;
        }
        if accumulated.is_empty() {
            self.created_at = now.to_string();
        }
        self.break_pending = false;
        sealed
    }
}

impl AssistantSegment {
    /// Ends the message at once, with `text` when none came in before.
    fn finish(&mut self, accumulated: &mut String, text: &str) -> SealedSegment {
        if accumulated.is_empty() {
            accumulated.push_str(text);
        }
        self.sealed_any = true;
        SealedSegment {
            msg_id: std::mem::replace(&mut self.msg_id, format!("msg-{}", Uuid::new_v4())),
            created_at: self.created_at.clone(),
            text: std::mem::take(accumulated),
        }
    }
}

fn now_iso_millis() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

// ---------------------------------------------------------------------------
// Codex `app-server` JSON-RPC Client (Streaming + Steer + Approvals + RateLimits)
// ---------------------------------------------------------------------------

pub struct CodexAppServerTurnParams<'a> {
    /// Everything set for the account, its Codex home included.
    pub environment: Vec<(String, String)>,
    pub additional_directories: &'a [String],
    pub state: &'a Arc<AppState>,
    pub bin_path: &'a Path,
    pub thread_id: &'a str,
    pub turn_id: &'a str,
    pub cwd: Option<&'a str>,
    pub codex_home: Option<PathBuf>,
    pub fast_mode: Option<bool>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    /// Tokens of a chosen context window; Codex caps it at what the model has.
    pub context_window: Option<u64>,
    pub runtime_mode: &'a str,
    pub plan_mode: bool,
    pub resume_id: Option<&'a str>,
    pub prompt: &'a str,
    pub image_attachments: &'a [(PathBuf, String)],
    pub fast_tools_mcp_url: Option<&'a str>,
    pub fast_tools_mcp_token: Option<&'a str>,
    pub connectors: &'a [(String, String)],
}

pub enum CodexTurnOutcome {
    Completed,
    Interrupted,
    FallbackToExec(String),
    Failed(String),
}

fn map_codex_runtime_mode(runtime_mode: &str) -> (&'static str, &'static str, &'static str) {
    match runtime_mode {
        "approval-required" => ("untrusted", "user", "read-only"),
        "auto" => ("on-request", "auto_review", "workspace-write"),
        _ => ("never", "user", "danger-full-access"),
    }
}

/// The waiting message that a `userMessage` item of Codex shows as read. Codex versions before
/// `clientUserMessageId` only repeat the text.
fn take_read(unread: &mut Vec<(String, String)>, item: &Value) -> Option<String> {
    let at = match item["clientId"].as_str() {
        Some(id) => unread.iter().position(|(waiting, _)| waiting == id),
        None => {
            let content = item["content"].as_array().into_iter().flatten();
            let said: Vec<&str> = content.filter_map(|part| part["text"].as_str()).collect();
            unread.iter().position(|(_, text)| said.contains(&text.as_str()))
        }
    };
    at.map(|at| unread.remove(at).0)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_codex_app_server_turn<FDelta, FAct, FReason, FSeal>(
    params: &CodexAppServerTurnParams<'_>,
    cancel_rx: &mut oneshot::Receiver<()>,
    steer_rx: &mut mpsc::UnboundedReceiver<LiveMessage>,
    tasks_rx: &mut mpsc::UnboundedReceiver<TaskRequest>,
    accumulated_text: &mut String,
    observed_resume_id: &mut Option<String>,
    reasoning: &mut ReasoningTracker,
    segment: &mut AssistantSegment,
    subagents: &mut NativeSubagentMaterializer,
    child_streams: &mut ChildConversationStreams,
    emit_delta: &FDelta,
    emit_act: &FAct,
    emit_reasoning: &FReason,
    seal_message: &FSeal,
) -> CodexTurnOutcome
where
    FDelta: Fn(&AppState, &str, &str, &str, &str, &str, &str),
    FAct: Fn(&AppState, &str, &str, &str, &str, &str, Value),
    FReason: Fn(&AppState, &str, &str, &ReasoningActivity),
    FSeal: Fn(&AppState, &str, &str, &SealedSegment),
{
    // Reasoning item and summary part currently streaming; a new part is a new paragraph.
    let mut current_reasoning: Option<(String, i64)> = None;
    let mut generated_images: Vec<String> = Vec::new();
    let mut turn_tokens = crate::token_usage::CodexTurnTokens::default();
    // Each Codex `agentMessage` item is its own message.
    let mut current_text_item: Option<String> = None;
    let mut cmd = build_spawn_command(params.bin_path);
    let codex_home = params
        .codex_home
        .clone()
        .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
        .unwrap_or_else(|| params.state.config.home_dir.join(".codex"));
    cmd.envs(params.environment.iter().map(|(name, value)| (name, value)));
    if let (Some(url), Some(token)) = (params.fast_tools_mcp_url, params.fast_tools_mcp_token) {
        cmd.env(
            crate::rpc::server_and_provider::mcp::CODEX_GATEWAY_TOKEN_ENV,
            token,
        );
        crate::rpc::server_and_provider::mcp::configure_codex(&mut cmd, url, params.connectors);
        crate::rpc::server_and_provider::mcp::exclude_gateway_token_from_codex_shells(
            &mut cmd,
            &codex_home,
        );
    }
    cmd.args(
        crate::background_compaction::codex_args(params.state, params.bin_path, &codex_home).await,
    );
    cmd.arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let cwd_str = params.cwd.filter(|s| Path::new(s).is_dir()).unwrap_or(".");
    cmd.current_dir(cwd_str);
    for (k, v) in params.state.gitlab_auth.child_env_for_scope(None).await {
        cmd.env(k, v);
    }

    // Stop the whole tree (npm shim -> node) with the child, not just the shim.
    let (mut child, tree) = match spawn_agent(params.state, &mut cmd) {
        Ok(spawned) => spawned,
        Err(e) => {
            return CodexTurnOutcome::FallbackToExec(format!(
                "Failed to start codex app-server: {e}"
            ));
        }
    };
    params.state.economy.own(child.id(), params.thread_id);
    let Some(mut stdin) = child.stdin.take() else {
        return CodexTurnOutcome::FallbackToExec("codex app-server stdin unavailable".to_string());
    };
    let Some(stdout) = child.stdout.take() else {
        return CodexTurnOutcome::FallbackToExec("codex app-server stdout unavailable".to_string());
    };
    let stderr = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        let mut buf = String::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_string(&mut buf).await;
        }
        buf
    });
    let mut lines = BufReader::new(stdout).lines();

    async fn send_rpc(
        stdin: &mut tokio::process::ChildStdin,
        payload: Value,
    ) -> Result<(), String> {
        let line = format!("{payload}\n");
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("codex app-server write error: {e}"))?;
        let _ = stdin.flush().await;
        Ok(())
    }

    if let Err(e) = send_rpc(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "clientInfo": { "name": "saint", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": { "experimentalApi": true }
            }
        }),
    )
    .await
    {
        let _ = child.kill().await;
        return CodexTurnOutcome::FallbackToExec(e);
    }

    let (approval_policy, approvals_reviewer, sandbox) =
        map_codex_runtime_mode(params.runtime_mode);
    let thread_config = params
        .context_window
        .map(|window| json!({ "model_context_window": window }));
    let mut initialized = false;
    let mut provider_thread_id: Option<String> = None;
    let mut provider_turn_id: Option<String> = None;
    let mut next_id: u64 = 2;
    let mut thread_open_req_id: Option<u64> = None;
    let mut turn_start_req_id: Option<u64> = None;
    // Sub-agent conversations the root conversation launches write to their own child threads.
    let mut conversation_router = CodexConversationRouter::default();
    let mut plan_draft = crate::codex_notices::PlanDraft::default();
    let mut last_rate_limits: Option<Value> = None;
    // Whether each steer is a message that waits in the queue, by request.
    let mut steer_req_ids: HashMap<u64, bool> = HashMap::new();
    // The waiting messages Codex was given and has not read, with their text.
    let mut unread: Vec<(String, String)> = Vec::new();
    let mut tasks = CodexTasks::default();
    // The gateway authorizes the calls of an active group's coordinator itself.
    let saint_tools = if params.plan_mode {
        requests::SaintTools::Ask
    } else {
        requests::SaintTools::of(params.state, params.thread_id, params.turn_id)
    };

    loop {
        tokio::select! {
            _ = &mut *cancel_rx => {
                // Codex runs each command in a session of its own and may leave it running.
                let members = tree.members();
                if let (Some(ref ptid), Some(ref pturn)) = (&provider_thread_id, &provider_turn_id) {
                    let int_id = next_id;
                    let _ = send_rpc(&mut stdin, json!({
                        "jsonrpc": "2.0",
                        "id": int_id,
                        "method": "turn/interrupt",
                        "params": { "threadId": ptid, "turnId": pturn }
                    })).await;
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
                let _ = child.kill().await;
                members.kill();
                return CodexTurnOutcome::Interrupted;
            }
            Some(request) = tasks_rx.recv() => {
                if let Some(rpc) = tasks.request(next_id, request) {
                    next_id += 1;
                    let _ = send_rpc(&mut stdin, rpc).await;
                }
            }
            // One that comes earlier waits until Codex has named its turn.
            Some(steer) = steer_rx.recv(), if provider_thread_id.is_some() && provider_turn_id.is_some() => {
                let s_id = next_id;
                next_id += 1;
                steer_req_ids.insert(s_id, steer.waiting_id.is_some());
                let mut input = vec![json!({ "type": "text", "text": steer.text })];
                input.extend(steer.images.iter().map(|(path, _)| {
                    json!({ "type": "localImage", "path": path.to_string_lossy() })
                }));
                let mut request = json!({
                    "threadId": provider_thread_id,
                    "expectedTurnId": provider_turn_id,
                    "input": input,
                });
                if let Some(id) = steer.waiting_id {
                    request["clientUserMessageId"] = json!(id);
                    unread.push((id, steer.text));
                }
                let _ = send_rpc(&mut stdin, json!({
                    "jsonrpc": "2.0",
                    "id": s_id,
                    "method": "turn/steer",
                    "params": request,
                })).await;
            }
            line_res = lines.next_line() => {
                match line_res {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() { continue; }
                        let Ok(val) = serde_json::from_str::<Value>(trimmed) else { continue; };

                        // Handle server -> client JSON-RPC requests & notifications
                        if let Some(method) = val.get("method").and_then(Value::as_str) {
                            let rpc_id = val.get("id").cloned();
                            // Notifications of a child conversation go to its child thread, and
                            // its lifecycle (a child `turn/completed`) never ends this turn.
                            // Server requests (approvals, user input) stay on this thread.
                            if rpc_id.is_none() {
                                let notification_params = val.get("params").cloned().unwrap_or(Value::Null);
                                match conversation_router.route(
                                    params.state,
                                    subagents,
                                    method,
                                    &notification_params,
                                    turn_start_req_id.is_some(),
                                ) {
                                    CodexNotificationTarget::Parent => {}
                                    CodexNotificationTarget::Drop => continue,
                                    CodexNotificationTarget::Lifecycle { provider_thread_id } => {
                                        tasks.on_notification(&provider_thread_id, method, &notification_params);
                                        handle_codex_child_lifecycle(
                                            params.state,
                                            subagents,
                                            child_streams,
                                            &provider_thread_id,
                                            method,
                                            &notification_params,
                                            emit_act,
                                            emit_reasoning,
                                            seal_message,
                                        );
                                        continue;
                                    }
                                    CodexNotificationTarget::Child { thread_id: child_thread_id, provider_thread_id } => {
                                        tasks.on_notification(&provider_thread_id, method, &notification_params);
                                        handle_codex_child_notification(
                                            params.state,
                                            subagents,
                                            child_streams,
                                            &child_thread_id,
                                            method,
                                            &notification_params,
                                            emit_delta,
                                            emit_act,
                                            emit_reasoning,
                                            seal_message,
                                        );
                                        continue;
                                    }
                                }
                            }
                            if rpc_id.is_none() {
                                if let Some(plan) = plan_draft.on_notification(method, &val["params"]) {
                                    crate::proposed_plans::propose(params.state, params.thread_id, params.turn_id, &plan);
                                }
                                if let Some((tone, kind, summary, payload)) = crate::codex_notices::notice(method, &val["params"]) {
                                    // Codex repeats unchanged limits with every request.
                                    let repeated = kind == "account.rate-limits.updated"
                                        && last_rate_limits.replace(payload.clone()).as_ref() == Some(&payload);
                                    if !repeated {
                                        emit_act(params.state, params.thread_id, params.turn_id, tone, kind, &summary, payload);
                                    }
                                }
                            }
                            match method {
                                "item/commandExecution/requestApproval"
                                | "item/fileChange/requestApproval"
                                | "item/fileRead/requestApproval"
                                | "item/permissions/requestApproval"
                                | "mcpServer/elicitation/request" => {
                                    if let Some(id_val) = rpc_id {
                                        let request = val.get("params").cloned().unwrap_or(Value::Null);
                                        if method == requests::ELICITATION && !requests::is_mcp_tool_approval(&request) {
                                            // A form or URL prompt, which no card can show.
                                            let _ = send_rpc(&mut stdin, json!({
                                                "jsonrpc": "2.0",
                                                "id": id_val,
                                                "result": requests::codex_approval_result(method, &request, "cancel"),
                                            })).await;
                                            emit_act(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                "error",
                                                "runtime.error",
                                                "Saint declined an MCP elicitation it cannot render yet.",
                                                json!({ "provider": "codex" }),
                                            );
                                            continue;
                                        }
                                        let request_type = requests::codex_request_type(method);
                                        let req_id = format!("apr-{}", Uuid::new_v4());
                                        let unasked = params.runtime_mode == "full-access"
                                            || requests::saint_tool_of_approval(method, &request).is_some_and(|tool| saint_tools.allow(tool))
                                            || (requests::widens_session(request_type)
                                                && params.state.turn_runtime.use_session_grant(params.thread_id, params.runtime_mode));
                                        let decision = if unasked {
                                            "accept".to_string()
                                        } else {
                                            let Some(rx) = params
                                                .state
                                                .turn_runtime
                                                .register_pending_approval(params.state, params.thread_id, params.turn_id, &req_id, request_type)
                                                .await else {
                                                    tree.kill();
                                                    let _ = child.kill().await;
                                                    return CodexTurnOutcome::Interrupted;
                                                };
                                            let summary = val
                                                .pointer("/params/command")
                                                .or_else(|| val.pointer("/params/reason"))
                                                .and_then(Value::as_str)
                                                .unwrap_or("Codex approval requested");
                                            emit_act(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                "approval",
                                                "approval.requested",
                                                summary,
                                                requests::approval_requested(
                                                    &req_id,
                                                    request_type,
                                                    requests::codex_request_detail(&request).as_deref(),
                                                    &request,
                                                ),
                                            );
                                            tokio::select! {
                                                // Cancelling also answers the request with "cancel".
                                                biased;
                                                _ = &mut *cancel_rx => {
                                                    tree.kill();
                                                    let _ = child.kill().await;
                                                    return CodexTurnOutcome::Interrupted;
                                                }
                                                res = rx => res.unwrap_or_else(|_| "decline".to_string()),
                                            }
                                        };
                                        let result_body = requests::codex_approval_result(method, &request, &decision);
                                        let sent = send_rpc(&mut stdin, json!({
                                            "jsonrpc": "2.0",
                                            "id": id_val,
                                            "result": result_body,
                                        })).await;
                                        if let Err(error) = settle_response(
                                            params.state, params.thread_id, params.turn_id, "approval",
                                            (!unasked).then_some(req_id.as_str()), sent,
                                        ) {
                                            let _=child.kill().await;
                                            return CodexTurnOutcome::Failed(error);
                                        }
                                        if decision == "acceptForSession" && requests::widens_session(request_type) {
                                            params.state.turn_runtime.grant_session(params.thread_id, params.runtime_mode);
                                        }
                                        if !unasked {
                                            emit_act(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                "approval",
                                                "approval.resolved",
                                                "Approval resolved",
                                                requests::approval_resolved(&req_id, request_type, &decision),
                                            );
                                        }
                                    }
                                }
                                "item/tool/requestUserInput" => {
                                    if let Some(id_val) = rpc_id {
                                        let Some(questions) = requests::codex_questions(&val["params"]) else {
                                            // Codex would wait forever for a question nobody can see.
                                            let _ = send_rpc(&mut stdin, json!({
                                                "jsonrpc": "2.0",
                                                "id": id_val,
                                                "error": {
                                                    "code": -32602,
                                                    "message": "item/tool/requestUserInput did not include a renderable question.",
                                                },
                                            })).await;
                                            emit_act(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                "error",
                                                "runtime.error",
                                                "Codex asked a question Saint could not render, so it was declined.",
                                                json!({ "provider": "codex" }),
                                            );
                                            continue;
                                        };
                                        let req_id = format!("uin-{}", Uuid::new_v4());
                                        let Some(rx) = params
                                            .state
                                            .turn_runtime
                                            .register_pending_user_input(params.state, params.thread_id, params.turn_id, &req_id)
                                            .await else {
                                                tree.kill();
                                                let _ = child.kill().await;
                                                return CodexTurnOutcome::Interrupted;
                                            };
                                        emit_act(
                                            params.state,
                                            params.thread_id,
                                            params.turn_id,
                                            "approval",
                                            "user-input.requested",
                                            "Codex requested user input",
                                            json!({
                                                "requestId": req_id,
                                                "questions": questions,
                                            }),
                                        );
                                        let answers = tokio::select! {
                                            _ = &mut *cancel_rx => {
                                                tree.kill();
                                                let _ = child.kill().await;
                                                return CodexTurnOutcome::Interrupted;
                                            }
                                            res = rx => match res {
                                                Ok(value) => value,
                                                Err(_) => {
                                                    tree.kill();
                                                    let _ = child.kill().await;
                                                    return CodexTurnOutcome::Interrupted;
                                                }
                                            },
                                        };
                                        let sent = send_rpc(&mut stdin, json!({
                                            "jsonrpc": "2.0",
                                            "id": id_val,
                                            "result": { "answers": answers },
                                        })).await;
                                        if let Err(error) = settle_response(
                                            params.state, params.thread_id, params.turn_id, "userInput",
                                            Some(req_id.as_str()), sent,
                                        ) {
                                            let _=child.kill().await;
                                            return CodexTurnOutcome::Failed(error);
                                        }
                                        emit_act(
                                            params.state,
                                            params.thread_id,
                                            params.turn_id,
                                            "info",
                                            "user-input.resolved",
                                            "User input submitted",
                                            requests::user_input_resolved(&req_id, &answers),
                                        );
                                    }
                                }
                                "item/agentMessage/delta" => {
                                    if let Some(delta) = val.pointer("/params/delta").and_then(Value::as_str) {
                                        if !delta.is_empty() {
                                            let item_id = val.pointer("/params/itemId").and_then(Value::as_str);
                                            if let Some(item_id) = item_id {
                                                if current_text_item.as_deref().is_some_and(|cur| cur != item_id) {
                                                    segment.mark_break();
                                                }
                                                current_text_item = Some(item_id.to_string());
                                            }
                                            if let Some(sealed) = segment.before_text(accumulated_text, &now_iso_millis()) {
                                                seal_message(params.state, params.thread_id, params.turn_id, &sealed);
                                            }
                                            accumulated_text.push_str(delta);
                                            emit_delta(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                &segment.msg_id,
                                                &segment.created_at,
                                                delta,
                                                accumulated_text,
                                            );
                                        }
                                    }
                                }
                                "item/reasoning/summaryTextDelta" => {
                                    if let Some(delta) = val.pointer("/params/delta").and_then(Value::as_str) {
                                        let item_id = val.pointer("/params/itemId").and_then(Value::as_str).unwrap_or("");
                                        let part = val.pointer("/params/summaryIndex").and_then(Value::as_i64).unwrap_or(0);
                                        let mut chunk = String::new();
                                        match &current_reasoning {
                                            Some((cur, _)) if cur != item_id => {
                                                if let Some(row) = reasoning.settle("completed") {
                                                    emit_reasoning(params.state, params.thread_id, params.turn_id, &row);
                                                }
                                            }
                                            Some((_, cur_part)) if *cur_part != part => chunk.push_str("\n\n"),
                                            _ => {}
                                        }
                                        current_reasoning = Some((item_id.to_string(), part));
                                        chunk.push_str(delta);
                                        segment.mark_break();
                                        if let Some(row) = reasoning.push(&chunk, &now_iso_millis(), std::time::Instant::now()) {
                                            emit_reasoning(params.state, params.thread_id, params.turn_id, &row);
                                        }
                                    }
                                }
                                "item/started" | "item/completed" => {
                                    if let Some(item) = val.pointer("/params/item") {
                                        let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                                        if itype == "userMessage" {
                                            if let Some(id) = take_read(&mut unread, item) {
                                                crate::rpc::orchestration::waiting_message_read(params.state, params.thread_id, &id).await;
                                            }
                                        }
                                        if itype == "reasoning" && method == "item/completed" {
                                            // Without streamed summary deltas the completed item is the only copy.
                                            if current_reasoning.is_none() {
                                                let summary = item
                                                    .get("summary")
                                                    .and_then(Value::as_array)
                                                    .map(|parts| {
                                                        parts
                                                            .iter()
                                                            .filter_map(|p| p.as_str().or_else(|| p.get("text").and_then(Value::as_str)))
                                                            .map(str::trim)
                                                            .filter(|p| !p.is_empty())
                                                            .collect::<Vec<_>>()
                                                            .join("\n\n")
                                                    })
                                                    .unwrap_or_default();
                                                let _ = reasoning.push(&summary, &now_iso_millis(), std::time::Instant::now());
                                            }
                                            if let Some(row) = reasoning.settle("completed") {
                                                emit_reasoning(params.state, params.thread_id, params.turn_id, &row);
                                            }
                                            current_reasoning = None;
                                            segment.mark_break();
                                        } else if method == "item/started" && itype != "reasoning" {
                                            if let Some(row) = reasoning.settle("completed") {
                                                emit_reasoning(params.state, params.thread_id, params.turn_id, &row);
                                            }
                                            current_reasoning = None;
                                        }
                                        let completed = method == "item/completed";
                                        if let Some(row) = crate::tool_rows::codex_row(completed, &val["params"]) {
                                            emit_act(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                "tool",
                                                row.kind,
                                                &row.summary,
                                                row.payload,
                                            );
                                        }
                                        let questions = (completed && itype == "agentMessage")
                                            .then(|| crate::async_questions::of_item(item))
                                            .flatten();
                                        if let Some(questions) = questions {
                                            if current_text_item.as_deref() != item["id"].as_str() {
                                                segment.mark_break();
                                            }
                                            if let Some(sealed) = segment.before_text(accumulated_text, &now_iso_millis()) {
                                                seal_message(params.state, params.thread_id, params.turn_id, &sealed);
                                            }
                                            let text = item["text"].as_str().unwrap_or_default();
                                            let sealed = segment.finish(accumulated_text, text);
                                            seal_message(params.state, params.thread_id, params.turn_id, &sealed);
                                            crate::async_questions::attach(
                                                params.state,
                                                params.thread_id,
                                                &sealed.msg_id,
                                                &questions,
                                            );
                                            current_text_item = None;
                                        }
                                        if completed {
                                            if let Some(image) = crate::tool_rows::codex_generated_image(item) {
                                                let kept = crate::hub_outputs::keep_generated_image(
                                                    params.state,
                                                    params.thread_id,
                                                    params.turn_id,
                                                    image,
                                                    &codex_home,
                                                )
                                                .await;
                                                generated_images.push(kept.unwrap_or_else(|| image.to_string()));
                                            }
                                        }
                                    }
                                }
                                "thread/tokenUsage/updated" => {
                                    let payload = crate::token_usage::codex_context_window(
                                        &val["params"],
                                        provider_thread_id.as_deref(),
                                    );
                                    if let Some(mut payload) = payload {
                                        turn_tokens.count(&val["params"], &mut payload);
                                        emit_act(
                                            params.state,
                                            params.thread_id,
                                            params.turn_id,
                                            "info",
                                            "context-window.updated",
                                            "Context usage updated",
                                            payload,
                                        );
                                    }
                                }
                                "turn/completed" => {
                                    let status = val
                                        .pointer("/params/turn/status")
                                        .or_else(|| val.pointer("/params/status"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("completed");
                                    let _ = child.kill().await;
                                    if let Some(images) =
                                        crate::tool_rows::generated_images_markdown(&generated_images, accumulated_text)
                                    {
                                        let delta = if accumulated_text.trim().is_empty() {
                                            images
                                        } else {
                                            format!("\n\n{images}")
                                        };
                                        accumulated_text.push_str(&delta);
                                        emit_delta(
                                            params.state,
                                            params.thread_id,
                                            params.turn_id,
                                            &segment.msg_id,
                                            &segment.created_at,
                                            &delta,
                                            accumulated_text,
                                        );
                                    }
                                    if status == "interrupted" {
                                        return CodexTurnOutcome::Interrupted;
                                    }
                                    if status == "failed" {
                                        let err_msg = val
                                            .pointer("/params/turn/error/message")
                                            .or_else(|| val.pointer("/params/error/message"))
                                            .and_then(Value::as_str)
                                            .unwrap_or("Codex turn failed.")
                                            .to_string();
                                        return CodexTurnOutcome::Failed(err_msg);
                                    }
                                    return CodexTurnOutcome::Completed;
                                }
                                _ => {
                                    if let Some(id_val) = rpc_id {
                                        let _ = send_rpc(&mut stdin, json!({
                                            "jsonrpc": "2.0",
                                            "id": id_val,
                                            "error": {
                                                "code": -32601,
                                                "message": format!("Unsupported server request: {method}"),
                                            },
                                        })).await;
                                    }
                                }
                            }
                            continue;
                        }

                        let resp_id = val.get("id").and_then(Value::as_u64);
                        if let Some(err) = val.get("error") {
                            let msg = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("Codex app-server error")
                                .to_string();
                            if tasks.on_refusal(resp_id, &msg) {
                                continue;
                            }
                            // A refused steer does not end the turn it was meant for.
                            if let Some(waits) = resp_id.and_then(|id| steer_req_ids.remove(&id)) {
                                if waits {
                                    // It is still in the queue and gets a turn of its own.
                                    tracing::debug!(%msg, "Codex did not take a message during its turn");
                                    continue;
                                }
                                emit_act(
                                    params.state,
                                    params.thread_id,
                                    params.turn_id,
                                    "info",
                                    "runtime.warning",
                                    "Runtime warning",
                                    json!({ "message": msg, "detail": msg }),
                                );
                                continue;
                            }
                            if !initialized {
                                let _ = child.kill().await;
                                return CodexTurnOutcome::FallbackToExec(msg);
                            }
                            if resp_id == thread_open_req_id && params.resume_id.is_some() && provider_thread_id.is_none() {
                                let req_id = next_id;
                                next_id += 1;
                                thread_open_req_id = Some(req_id);
                                if let Err(e) = send_rpc(&mut stdin, json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "method": "thread/start",
                                    "params": {
                                        "cwd": cwd_str,
                                        "approvalPolicy": approval_policy,
                                        "approvalsReviewer": approvals_reviewer,
                                        "sandbox": sandbox,
                                        "config": thread_config,
                                    }
                                })).await {
                                    let _ = child.kill().await;
                                    return CodexTurnOutcome::Failed(e);
                                }
                                continue;
                            }
                            let _ = child.kill().await;
                            return CodexTurnOutcome::Failed(msg);
                        }

                        if resp_id == Some(1) {
                            initialized = true;
                            let _ = send_rpc(&mut stdin, json!({
                                "jsonrpc": "2.0",
                                "method": "initialized",
                                "params": {}
                            })).await;
                            let req_id = next_id;
                            next_id += 1;
                            thread_open_req_id = Some(req_id);
                            let open_res = if let Some(rid) = params.resume_id {
                                send_rpc(&mut stdin, json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "method": "thread/resume",
                                    "params": {
                                        "threadId": rid,
                                        "cwd": cwd_str,
                                        "approvalPolicy": approval_policy,
                                        "approvalsReviewer": approvals_reviewer,
                                        "sandbox": sandbox,
                                        "config": thread_config,
                                        "excludeTurns": true,
                                    }
                                })).await
                            } else {
                                send_rpc(&mut stdin, json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "method": "thread/start",
                                    "params": {
                                        "cwd": cwd_str,
                                        "approvalPolicy": approval_policy,
                                        "approvalsReviewer": approvals_reviewer,
                                        "sandbox": sandbox,
                                        "config": thread_config,
                                    }
                                })).await
                            };
                            if let Err(e) = open_res {
                                let _ = child.kill().await;
                                return CodexTurnOutcome::Failed(e);
                            }
                            continue;
                        }

                        if resp_id.is_some() && resp_id == thread_open_req_id && provider_thread_id.is_none() {
                            let ptid = val
                                .pointer("/result/thread/id")
                                .or_else(|| val.pointer("/result/threadId"))
                                .and_then(Value::as_str)
                                .map(ToString::to_string)
                                .or_else(|| params.resume_id.map(ToString::to_string))
                                .unwrap_or_default();
                            if ptid.is_empty() {
                                let _ = child.kill().await;
                                return CodexTurnOutcome::FallbackToExec("codex app-server returned empty threadId".to_string());
                            }
                            *observed_resume_id = Some(ptid.clone());
                            provider_thread_id = Some(ptid.clone());
                            conversation_router.set_root(&ptid);

                            let mut input_items: Vec<Value> = Vec::new();
                            let prompt_text = if params.prompt.trim().is_empty() && !params.image_attachments.is_empty() {
                                "Please inspect the attached image(s)."
                            } else {
                                params.prompt
                            };
                            if !prompt_text.is_empty() {
                                input_items.push(json!({ "type": "text", "text": prompt_text }));
                            }
                            for (img_path, _) in params.image_attachments {
                                input_items.push(json!({
                                    "type": "localImage",
                                    "path": img_path.to_string_lossy(),
                                }));
                            }
                            let mut turn_params = json!({
                                "threadId": ptid,
                                "input": input_items,
                                // Ask for readable reasoning summaries; Codex omits them otherwise.
                                "summary": "auto",
                            });
                            if sandbox == "workspace-write" && !params.additional_directories.is_empty() {
                                turn_params["sandboxPolicy"] = json!({
                                    "type": "workspaceWrite",
                                    "writableRoots": params.additional_directories,
                                });
                            }
                            if let Some(m) = params.model.filter(|m| !m.is_empty() && *m != "default" && *m != "auto") {
                                turn_params["model"] = json!(m);
                            }
                            if let Some(eff) = params.effort.filter(|e| !e.is_empty() && *e != "auto") {
                                turn_params["effort"] = json!(eff);
                            }
                            let mode = crate::codex_notices::collaboration_mode(
                                params.plan_mode,
                                turn_params["model"].as_str(),
                                turn_params["effort"].as_str(),
                                &val["result"],
                            );
                            match mode {
                                Some(mode) => turn_params["collaborationMode"] = mode,
                                None if params.plan_mode => {
                                    let _ = child.kill().await;
                                    return CodexTurnOutcome::Failed(
                                        "This Codex CLI has no plan mode. Update it, then try again.".to_string(),
                                    );
                                }
                                None => {}
                            }
                            if let Some(fast) = params.fast_mode {
                                turn_params["serviceTier"] = json!(if fast { "fast" } else { "default" });
                            }
                            let treq = next_id;
                            next_id += 1;
                            turn_start_req_id = Some(treq);
                            if let Err(e) = send_rpc(&mut stdin, json!({
                                "jsonrpc": "2.0",
                                "id": treq,
                                "method": "turn/start",
                                "params": turn_params,
                            })).await {
                                let _ = child.kill().await;
                                return CodexTurnOutcome::Failed(e);
                            }
                            continue;
                        }

                        if resp_id.is_some() && resp_id == turn_start_req_id {
                            provider_turn_id = val
                                .pointer("/result/turn/id")
                                .or_else(|| val.pointer("/result/turnId"))
                                .and_then(Value::as_str)
                                .map(ToString::to_string);
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        }
    }

    let stderr_out = stderr_task.await.unwrap_or_default();
    let _ = child.kill().await;
    if !initialized {
        return CodexTurnOutcome::FallbackToExec(stderr_out.trim().to_string());
    }
    // Codex says when a turn is complete. Text without that is the part before a crash.
    CodexTurnOutcome::Failed(if stderr_out.trim().is_empty() {
        "Codex app-server closed before completing the turn.".to_string()
    } else {
        stderr_out.trim().to_string()
    })
}

/// Queries `account/rateLimits/read` via a short-lived `codex app-server` subprocess
/// (used by Phase B Codex `resetCredits` usage parity).
pub async fn query_codex_rate_limits(
    bin_path: &Path,
    environment: &[(String, String)],
) -> Option<Value> {
    query_codex_catalog_or_limits(bin_path, environment, "account/rateLimits/read").await
}

/// Codex's own list of models (`codex debug models`), which tells their context windows.
/// `None` when this Codex has no such command.
pub(crate) async fn codex_model_catalog(
    bin_path: &Path,
    environment: &[(String, String)],
) -> Option<Value> {
    let mut cmd = build_spawn_command(bin_path);
    cmd.envs(environment.iter().map(|(name, value)| (name, value)));
    cmd.args(["debug", "models"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let (child, _tree) = saint_providers::process_tree::spawn(&mut cmd).ok()?;
    let output = tokio::time::timeout(Duration::from_secs(6), child.wait_with_output()).await;
    serde_json::from_slice(&output.ok()?.ok()?.stdout).ok()
}

pub async fn query_codex_catalog_or_limits(
    bin_path: &Path,
    environment: &[(String, String)],
    method: &str,
) -> Option<Value> {
    let mut cmd = build_spawn_command(bin_path);
    cmd.envs(environment.iter().map(|(name, value)| (name, value)));
    cmd.arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let (mut child, _tree) = saint_providers::process_tree::spawn(&mut cmd).ok()?;
    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let mut lines = BufReader::new(stdout).lines();

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": { "name": "saint", "version": env!("CARGO_PKG_VERSION") },
            "capabilities": { "experimentalApi": true }
        }
    });
    let _ = stdin.write_all(format!("{init}\n").as_bytes()).await;
    let _ = stdin.flush().await;

    let res = tokio::time::timeout(Duration::from_secs(6), async {
        let mut models = Vec::new();
        let mut cursor = Value::Null;
        let mut request_id = 1;
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if val["id"].as_u64() != Some(request_id) {
                continue;
            }
            let result = val.get("result")?;
            if request_id == 1 {
                let initialized =
                    json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} });
                stdin
                    .write_all(format!("{initialized}\n").as_bytes())
                    .await
                    .ok()?;
            } else if method == "model/list" {
                let page = result
                    .get("data")
                    .or_else(|| result.get("items"))
                    .or_else(|| result.get("models"))?;
                models.extend(page.as_array()?.iter().cloned());
                let Some(next) = result["nextCursor"].as_str().filter(|s| !s.is_empty()) else {
                    return Some(Value::Array(models));
                };
                if cursor == next || request_id >= 101 {
                    return None;
                }
                cursor = json!(next);
            } else {
                return Some(result.clone());
            }
            request_id += 1;
            let params = if method == "model/list" {
                json!({ "cursor": cursor, "limit": 50, "includeHidden": false })
            } else {
                json!({})
            };
            let req =
                json!({ "jsonrpc": "2.0", "id": request_id, "method": method, "params": params });
            stdin.write_all(format!("{req}\n").as_bytes()).await.ok()?;
            stdin.flush().await.ok()?;
        }
        None
    })
    .await
    .ok()
    .flatten();

    let _ = child.kill().await;
    res
}

#[cfg(test)]
mod assistant_segment_tests {
    use super::*;

    #[test]
    fn text_after_a_tool_call_becomes_a_new_message() {
        let mut seg = AssistantSegment::new("msg-1", "t0");
        let mut acc = String::new();
        // First text is stamped when it starts, not when the turn started.
        assert_eq!(seg.before_text(&mut acc, "t1"), None);
        assert_eq!(seg.created_at, "t1");
        acc.push_str("I'll check the file.");
        assert_eq!(seg.before_text(&mut acc, "t2"), None);
        acc.push_str(" Still same segment.");

        seg.mark_break();
        let sealed = seg
            .before_text(&mut acc, "t4")
            .expect("previous segment sealed");
        assert_eq!(sealed.msg_id, "msg-1");
        assert_eq!(sealed.created_at, "t1");
        assert_eq!(sealed.text, "I'll check the file. Still same segment.");
        assert!(acc.is_empty());
        assert_ne!(seg.msg_id, "msg-1");
        assert_eq!(seg.created_at, "t4");
        assert!(seg.sealed_any);
    }

    #[test]
    fn a_break_before_any_text_does_not_seal_an_empty_message() {
        let mut seg = AssistantSegment::new("msg-1", "t0");
        let mut acc = String::new();
        seg.mark_break();
        assert_eq!(seg.before_text(&mut acc, "t1"), None);
        assert_eq!(seg.msg_id, "msg-1");
        assert!(!seg.sealed_any);
    }
}

#[cfg(test)]
mod reasoning_tracker_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn coalesces_chunks_into_one_stable_row_per_block() {
        let mut tracker = ReasoningTracker::new("thread-1", "turn-1");
        let t0 = Instant::now();
        let first = tracker
            .push("Let me ", "2026-01-01T00:00:00.000Z", t0)
            .expect("first preview");
        assert_eq!(first.id, "provider-reasoning:thread-1:turn-1:reasoning-1");
        assert_eq!(first.payload["status"], "inProgress");
        assert_eq!(first.payload["detail"], "Let me");
        assert_eq!(first.payload["data"]["toolCallId"], "turn-1:reasoning-1");

        // Inside the 250ms window chunks are buffered, not published.
        assert!(tracker
            .push("think.", "later", t0 + Duration::from_millis(10))
            .is_none());
        let preview = tracker
            .push(" More.", "later", t0 + Duration::from_millis(300))
            .expect("throttled preview");
        assert_eq!(preview.id, first.id);
        assert_eq!(preview.created_at, "2026-01-01T00:00:00.000Z");
        assert_eq!(preview.payload["detail"], "Let me think. More.");

        let settled = tracker.settle("completed").expect("settled row");
        assert_eq!(settled.id, first.id);
        assert_eq!(settled.payload["status"], "completed");
        assert_eq!(settled.payload["detail"], "Let me think. More.");
        assert!(tracker.settle("completed").is_none());

        let next = tracker
            .push("Second block", "t2", t0 + Duration::from_millis(400))
            .unwrap();
        assert_eq!(next.id, "provider-reasoning:thread-1:turn-1:reasoning-2");
        assert_eq!(
            tracker.settle("failed").unwrap().payload["status"],
            "failed"
        );
    }

    #[test]
    fn hides_empty_and_comment_only_thinking() {
        let mut tracker = ReasoningTracker::new("t", "u");
        let now = Instant::now();
        assert!(tracker.push("", "c", now).is_none());
        assert!(tracker.push("  \n", "c", now).is_none());
        assert!(tracker
            .push("<!-- signature -->", "c", now + Duration::from_secs(1))
            .is_none());
        assert!(tracker.settle("completed").is_none());
        assert_eq!(
            readable_reasoning_detail("<!-- a --> real"),
            Some("<!-- a --> real")
        );
        assert_eq!(readable_reasoning_detail("<!-- open"), Some("<!-- open"));
    }

    #[test]
    fn truncates_long_detail_on_char_boundaries() {
        let mut tracker = ReasoningTracker::new("t", "u");
        let long = "é".repeat(MAX_REASONING_DETAIL_CHARS + 50);
        tracker.push(&long, "c", Instant::now());
        let row = tracker.settle("completed").unwrap();
        let detail = row.payload["detail"].as_str().unwrap();
        assert_eq!(detail.chars().count(), MAX_REASONING_DETAIL_CHARS);
        assert!(detail.ends_with("..."));
    }
}

#[cfg(test)]
mod spawn_env_tests {
    use super::*;

    #[cfg(windows)]
    #[tokio::test]
    async fn batch_provider_accepts_quoted_config_under_a_spaced_path() {
        let shim = std::env::temp_dir().join(format!("Saint Codex {}.cmd", uuid::Uuid::new_v4()));
        std::fs::write(&shim, "@echo %3\r\n").unwrap();
        let result = build_spawn_command(&shim)
            .args([
                "-c",
                r#"mcp_servers.test.url="http://127.0.0.1""#,
                "app-server",
            ])
            .output()
            .await;
        std::fs::remove_file(shim).unwrap();
        let output = result.unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "app-server");
    }

    #[test]
    fn agent_processes_do_not_inherit_server_tokens() {
        std::env::set_var("SAINT_SPAWN_ENV_TEST_TOKEN", "secret");
        std::env::set_var("SAINT_GITLAB_SHIM_SPAWN_ENV_TEST", "kept");
        let cmd = build_spawn_command(Path::new("provider-cli"));
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        let removed = |key: &str| envs.iter().any(|(k, v)| *k == key && v.is_none());
        assert!(removed("SAINT_SPAWN_ENV_TEST_TOKEN"));
        assert!(!removed("SAINT_GITLAB_SHIM_SPAWN_ENV_TEST"));
        assert!(!removed("PATH"));
        std::env::remove_var("SAINT_SPAWN_ENV_TEST_TOKEN");
        std::env::remove_var("SAINT_GITLAB_SHIM_SPAWN_ENV_TEST");
    }
}
