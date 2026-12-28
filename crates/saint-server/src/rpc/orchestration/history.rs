//! What a provider that starts a conversation anew has to know of the one the user sees.
//!
//! The session a provider would resume ends with an edit, a revert, a stop, a handoff or a resume
//! the CLI refuses. The transcript stays, so the turn that starts without a session brings it
//! along. It is read when the turn starts: a message that waited or steered needs none, and one
//! sent long after a handoff needs more than what was said before it.

use std::collections::HashSet;

use super::*;

/// The conversation before this turn, or `None` when there is none. `carried` are the messages
/// the prompt has already.
pub(super) fn before_turn(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    carried: &[String],
) -> Option<String> {
    let read = || -> Result<Option<String>, saint_sqlite::SqliteStoreError> {
        let Some(db) = &state.db else { return Ok(None) };
        let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(thread) = db.get_thread_json(thread_id)? else {
            return Ok(None);
        };
        let mut skipped: HashSet<String> = carried.iter().cloned().collect();
        if let Some((Some((own, _)), _)) = db.turn_context(thread_id, turn_id)? {
            skipped.insert(own);
        }
        // They come with turns of their own.
        let waiting = db.waiting_messages()?.into_iter();
        skipped.extend(waiting.filter(|w| w.thread_id == thread_id).map(|w| w.message_id));
        let messages: Vec<Value> = thread["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| !m["id"].as_str().is_some_and(|id| skipped.contains(id)))
            .cloned()
            .collect();
        Ok(crate::provider_runtime::build_handoff_bootstrap_context(
            thread["title"].as_str().unwrap_or("Thread"),
            &reason(&thread, &messages),
            &messages,
        ))
    };
    read().unwrap_or_else(|error| {
        tracing::warn!(%error, thread_id, "Could not read the conversation for a new session");
        None
    })
}

fn reason(thread: &Value, messages: &[Value]) -> String {
    let handoff = thread["activities"]
        .as_array()
        .and_then(|rows| rows.iter().rev().find(|row| row["kind"] == "provider.handoff"));
    if let Some(handoff) = handoff {
        let name = |key: &str| handoff["payload"][key].as_str().unwrap_or_default();
        let (from, to) = (name("sourceProvider"), name("targetProvider"));
        return format!("provider handoff {from} -> {to}");
    }
    let imported = |m: &Value| m["source"] == "fork-import" || m["source"] == "handoff-import";
    if messages.iter().any(imported) {
        "fork/handoff".into()
    } else {
        "new provider session".into()
    }
}

/// Puts the conversation in front of the prompt of a turn that has no session to resume.
pub(super) fn bring_along(req: &mut LiveTurnRequest, carried: &[String]) {
    // A native command has to start the prompt.
    if req.woken.is_some() || crate::harness_policy::is_native_slash_command(&req.prompt) {
        return;
    }
    if let Some(history) = before_turn(&req.state, &req.thread_id, &req.turn_id, carried) {
        req.prompt = format!("{history}\n\n{}", req.prompt);
    }
}
