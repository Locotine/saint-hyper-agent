//! Asks before a message goes to a large Claude conversation that rested long enough to have
//! left the prompt cache (TypeScript `ProviderCommandReactor.ts`, `reviewsColdCache` and
//! `processClaudeCacheResponse`). The user can turn it off with
//! `confirmColdCacheResume`.
//!
//! The held message lives in memory: after a restart its review can only be cancelled, and the
//! message is still in the conversation to be sent again.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use serde_json::{json, Value};
use uuid::Uuid;

use super::{
    announce_message, client_thread_commands::set_claude_cache_review, emit_shell_thread_upserted,
    load_claude_state, load_settings, now_iso, start_queued_turn_execution,
};
use crate::{claude_cache, provider_runtime::QueuedTurnItem, rpc::RpcError, AppState};

const UNAVAILABLE: &str = "The saved message is unavailable or Claude is busy. Nothing was sent.";
const NOT_COMPACTED: &str = "Native compaction did not complete with a confirmed context boundary. The saved message was not sent.";

/// The messages that wait for an answer, by thread.
#[derive(Default)]
pub(crate) struct HeldTurns(Mutex<HashMap<String, (String, QueuedTurnItem)>>);

impl HeldTurns {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, (String, QueuedTurnItem)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn review_of(state: &AppState, thread_id: &str) -> Option<Value> {
    let db = state.db.as_ref()?.lock().ok()?;
    let thread = db.get_thread_shell_json(thread_id).ok().flatten()?;
    Some(thread["claudeCacheReview"].clone()).filter(Value::is_object)
}

/// Whether the thread waits for an answer, so that nothing else may be sent.
pub(super) fn is_open(state: &AppState, thread_id: &str) -> bool {
    review_of(state, thread_id).is_some()
}

/// What the user should review before `text` is sent, if anything.
pub(super) fn needed(
    state: &AppState,
    thread_id: &str,
    model_selection: &Value,
    text: &str,
    origin: Option<&str>,
) -> Option<Value> {
    let asked = model_selection["provider"] == "claudeAgent" && origin.unwrap_or("user") == "user";
    let command = text.split_whitespace().next();
    if !asked || command == Some("/compact") {
        return None;
    }
    let settings = load_settings(state);
    if settings.pointer("/providers/claudeAgent/confirmColdCacheResume") != Some(&json!(true)) {
        return None;
    }
    let (_, seen) = load_claude_state(state, thread_id);
    let mut seen = claude_cache::for_model(seen?, model_selection["model"].as_str());
    let (now, ask) = claude_cache::assess(&seen, chrono::Utc::now());
    seen["state"] = json!(now);
    ask.then_some(seen)
}

/// Keeps `turn` until the user answers. `source` is its `thread.turn-start-requested`.
pub(super) fn hold(
    state: &AppState,
    thread_id: &str,
    turn: QueuedTurnItem,
    source: i64,
    assessment: &Value,
) -> Result<i64, RpcError> {
    let now = now_iso();
    let review_id = format!("claude-cache:{source}:{}", Uuid::new_v4());
    let mut review = json!({
        "reviewId": review_id,
        "messageId": turn.message_id,
        "sourceEventSequence": source,
        "assessment": assessment,
        "requestedAt": now,
        "status": "pending",
        "createdAt": now,
    });
    if let Some(plan) = &turn.source_proposed_plan {
        review["sourceProposedPlan"] = plan.clone();
    }
    let mut held = state.held_turns.lock();
    held.insert(thread_id.to_string(), (review_id, turn));
    drop(held);
    set_claude_cache_review(state, thread_id, &review, &now, None)
}

/// Drops what waits when the session is stopped.
pub(super) fn drop_held(state: &AppState, thread_id: &str) {
    state.held_turns.lock().remove(thread_id);
    let open = review_of(state, thread_id).filter(|review| review["status"] != "compacting");
    if open.is_some() {
        publish(state, thread_id, &Value::Null);
    }
}

fn publish(state: &AppState, thread_id: &str, review: &Value) {
    match set_claude_cache_review(state, thread_id, review, &now_iso(), None) {
        Ok(sequence) => emit_shell_thread_upserted(state, thread_id, sequence),
        Err(error) => tracing::warn!(thread_id, error = %error.message, "cache review not saved"),
    }
}

fn fail(state: &AppState, thread_id: &str, review: &Value, error: &str) {
    let mut failed = review.clone();
    failed["status"] = json!("failed");
    failed["error"] = json!(error);
    publish(state, thread_id, &failed);
}

fn take(state: &AppState, thread_id: &str, review: &Value) -> Option<QueuedTurnItem> {
    let mut held = state.held_turns.lock();
    let (review_id, _) = held.get(thread_id)?;
    if review["reviewId"] != **review_id {
        return None;
    }
    held.remove(thread_id).map(|(_, turn)| turn)
}

fn send(state: &Arc<AppState>, thread_id: &str, turn: QueuedTurnItem) {
    publish(state, thread_id, &Value::Null);
    start_queued_turn_execution(state.clone(), thread_id, turn);
}

/// The first message that waited behind a cancelled review goes on. The cache is as cold as before,
/// so it is asked about in its turn.
fn go_on(state: &Arc<AppState>, thread_id: &str, source: i64) {
    let (state, thread_id) = (state.clone(), thread_id.to_string());
    tokio::spawn(async move {
        let turn_id = Uuid::new_v4().to_string();
        if !state.turn_runtime.occupy(&thread_id, &turn_id) {
            return;
        }
        let Some(turn) = state.turn_runtime.next_turn(&thread_id, &turn_id).await else {
            return;
        };
        let origin = turn.dispatch_origin.as_deref();
        let Some(assessment) = needed(
            &state,
            &thread_id,
            &turn.model_selection,
            &turn.prompt,
            origin,
        ) else {
            start_queued_turn_execution(state, &thread_id, turn);
            return;
        };
        state.turn_runtime.release(&thread_id, &turn_id);
        let held = hold(&state, &thread_id, turn.clone(), source, &assessment);
        match held {
            Ok(sequence) => {
                if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
                    let saved = db.promote_waiting_message(&thread_id, &turn.message_id);
                    super::warn_unsaved("queue state", saved);
                }
                announce_message(&state, &thread_id, &turn, json!({}));
                emit_shell_thread_upserted(&state, &thread_id, sequence);
            }
            Err(error) => {
                tracing::warn!(thread_id, error = %error.message, "cache review not saved");
            }
        }
    });
}

/// Carries out the user's answer to `review`.
pub(super) fn answer(state: &Arc<AppState>, thread_id: &str, review: &Value, decision: &str) {
    let source = review["sourceEventSequence"].as_i64().unwrap_or_default();
    let Some(turn) = take(state, thread_id, review) else {
        if decision == "cancel" {
            publish(state, thread_id, &Value::Null);
            go_on(state, thread_id, source);
        } else {
            fail(state, thread_id, review, UNAVAILABLE);
        }
        return;
    };
    match decision {
        "cancel" => {
            publish(state, thread_id, &Value::Null);
            go_on(state, thread_id, source);
        }
        "compact" => {
            let compaction = QueuedTurnItem {
                waits_for_tasks: false,
                joins_live_turn: false,
                command_id: None,
                // Nobody wrote it, so it shows no message.
                message_id: String::new(),
                turn_id: Uuid::new_v4().to_string(),
                prompt: "/compact".into(),
                image_attachments: Vec::new(),
                all_attachment_paths: Vec::new(),
                source_proposed_plan: None,
                ..turn.clone()
            };
            let mut compacting = review.clone();
            compacting["status"] = json!("compacting");
            compacting["compactionTurnId"] = json!(compaction.turn_id);
            if let Some(review) = compacting.as_object_mut() {
                review.remove("error");
            }
            let review_id = review["reviewId"].as_str().unwrap_or_default().to_string();
            let mut held = state.held_turns.lock();
            held.insert(thread_id.to_string(), (review_id, turn));
            drop(held);
            publish(state, thread_id, &compacting);
            start_queued_turn_execution(state.clone(), thread_id, compaction);
        }
        _ => send(state, thread_id, turn),
    }
}

/// Sends the held message once the compaction it waited for is done.
pub(super) fn after_compaction(state: &Arc<AppState>, thread_id: &str, turn_id: &str) {
    let waiting =
        |review: &Value| review["status"] == "compacting" && review["compactionTurnId"] == *turn_id;
    let Some(review) = review_of(state, thread_id).filter(waiting) else {
        return;
    };
    let activities = state.db.as_ref().and_then(|db| {
        let db = db.lock().ok()?;
        db.list_thread_activities_json(thread_id).ok()
    });
    let compacted = activities.unwrap_or_default().iter().any(|activity| {
        activity["turnId"] == *turn_id
            && activity["kind"] == "context-compaction"
            && activity["payload"]["state"] == "compacted"
    });
    match compacted.then(|| take(state, thread_id, &review)).flatten() {
        Some(turn) => send(state, thread_id, turn),
        None => fail(state, thread_id, &review, NOT_COMPACTED),
    }
}
