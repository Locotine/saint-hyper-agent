//! Client commands `thread.activity.append` and `thread.claude-cache.respond`.
//!
//! Port of the decider.ts cases, their ProjectionPipeline.ts projections
//! (`thread.activity-appended`, `thread.claude-cache-set`) and, for the cache review, the part
//! of ProviderCommandReactor.ts `processClaudeCacheResponse` that the Rust runtime can honor.

use serde_json::{json, Value};

use super::thread_metadata::{invariant_error, require_thread};
use super::{
    emit_domain_event, emit_domain_event_with_metadata, emit_shell_thread_upserted,
    record_command_receipt,
};
use crate::{rpc_ws::RpcError, AppState};

const ACTIVITY_TONES: [&str; 4] = ["info", "tool", "approval", "error"];

fn non_empty_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// `thread.activity.append`: appends a client-built activity (a slash-command result, an
/// automation or handoff note) and emits `thread.activity-appended`. The projected row takes
/// the activity's own `sequence`, else its append event's sequence (reported back as
/// `sequenceSource: "orchestration"`).
pub(crate) fn apply_thread_activity_append(
    state: &AppState,
    payload: &Value,
    command_id: Option<&str>,
) -> Result<Value, RpcError> {
    let cmd_type = "thread.activity.append";
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new("Missing threadId."))?;
    let require_unarchived = payload
        .get("requireUnarchived")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let activity = payload
        .get("activity")
        .filter(|a| a.is_object())
        .ok_or_else(|| RpcError::new("Missing activity."))?;
    let invalid = || RpcError::with_code("Invalid thread activity.", "INVALID_INPUT");
    let activity_id = non_empty_str(activity, "id").ok_or_else(invalid)?;
    let kind = non_empty_str(activity, "kind").ok_or_else(invalid)?;
    let summary = non_empty_str(activity, "summary").ok_or_else(invalid)?;
    let tone = activity
        .get("tone")
        .and_then(Value::as_str)
        .filter(|t| ACTIVITY_TONES.contains(t))
        .ok_or_else(invalid)?;
    let created_at = non_empty_str(activity, "createdAt").ok_or_else(invalid)?;
    let turn_id = match activity.get("turnId") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) => Some(id.as_str()),
        Some(_) => return Err(invalid()),
    };
    let own_sequence = match activity.get("sequence") {
        None => None,
        Some(v) => Some(v.as_i64().filter(|s| *s >= 0).ok_or_else(invalid)?),
    };
    let activity_payload = activity.get("payload").cloned().unwrap_or(Value::Null);
    require_thread(state, cmd_type, thread_id, require_unarchived)?;

    let metadata = match activity_payload.get("requestId").and_then(Value::as_str) {
        Some(request_id) => json!({ "requestId": request_id }),
        None => json!({}),
    };
    let seq = emit_domain_event_with_metadata(
        state,
        "thread",
        thread_id,
        "thread.activity-appended",
        command_id,
        json!({ "threadId": thread_id, "activity": activity }),
        metadata,
    );
    if let Some(db) = &state.db {
        db.lock()
            .map_err(|_| RpcError::new("Saint database is unavailable."))?
            .insert_thread_activity(
                activity_id,
                thread_id,
                turn_id,
                tone,
                kind,
                summary,
                &activity_payload.to_string(),
                Some(own_sequence.unwrap_or(seq)),
                created_at,
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
    }
    emit_shell_thread_upserted(state, thread_id, seq);
    record_command_receipt(state, command_id, "thread", thread_id, seq);
    Ok(json!({ "sequence": seq }))
}

fn set_claude_cache_review(
    state: &AppState,
    thread_id: &str,
    review: &Value,
    updated_at: &str,
    command_id: Option<&str>,
) -> Result<i64, RpcError> {
    if let Some(db) = &state.db {
        let column = if review.is_null() {
            rusqlite::types::Value::Null
        } else {
            rusqlite::types::Value::Text(review.to_string())
        };
        db.lock()
            .map_err(|_| RpcError::new("Saint database is unavailable."))?
            .patch_thread_columns(
                thread_id,
                &[("claude_cache_review_json", column)],
                Some(updated_at),
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
    }
    Ok(emit_domain_event(
        state,
        "thread",
        thread_id,
        "thread.claude-cache-set",
        command_id,
        json!({ "threadId": thread_id, "review": review, "updatedAt": updated_at }),
    ))
}

/// `thread.claude-cache.respond`: the user's answer to a pending (or failed) Claude cache
/// review. Emits `thread.claude-cache-set` (status `responding`) and
/// `thread.claude-cache-response-requested`, then settles the response:
///
/// * `cancel` clears the review, as the TypeScript reactor does.
/// * `continue` / `compact` need the held `thread.turn-start-requested` the TypeScript provider
///   reactor parked when it raised the review. The Rust runtime never holds a turn for a cache
///   review, so the saved message cannot be replayed: the review fails with the TypeScript
///   reactor's own "unavailable" error and nothing is sent.
pub(crate) fn apply_claude_cache_respond(
    state: &AppState,
    payload: &Value,
    command_id: Option<&str>,
    now: &str,
) -> Result<Value, RpcError> {
    let cmd_type = "thread.claude-cache.respond";
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new("Missing threadId."))?;
    let decision = payload
        .get("decision")
        .and_then(Value::as_str)
        .filter(|d| matches!(*d, "continue" | "compact" | "cancel"))
        .ok_or_else(|| RpcError::with_code("Invalid cache review decision.", "INVALID_INPUT"))?;
    let thread = require_thread(state, cmd_type, thread_id, false)?.unwrap_or(Value::Null);
    let review = &thread["claudeCacheReview"];
    let matches = review.is_object()
        && review["reviewId"].as_str() == payload.get("reviewId").and_then(Value::as_str)
        && review["messageId"].as_str() == payload.get("messageId").and_then(Value::as_str)
        && matches!(review["status"].as_str(), Some("pending" | "failed"));
    if !matches {
        // The decider returns no events; the engine rejects such a command.
        return Err(invariant_error(cmd_type, "Command produced no events."));
    }
    let mut responding = review.clone();
    responding["status"] = json!("responding");
    if let Some(obj) = responding.as_object_mut() {
        obj.remove("error");
    }
    set_claude_cache_review(state, thread_id, &responding, now, command_id)?;
    let seq = emit_domain_event(
        state,
        "thread",
        thread_id,
        "thread.claude-cache-response-requested",
        command_id,
        json!({
            "threadId": thread_id,
            "review": review,
            "decision": decision,
            "createdAt": now,
        }),
    );
    record_command_receipt(state, command_id, "thread", thread_id, seq);

    let settled = if decision == "cancel" {
        Value::Null
    } else {
        let unavailable =
            !thread["archivedAt"].is_null() || super::sidechat::is_expired_sidechat(&thread);
        let mut failed = review.clone();
        failed["status"] = json!("failed");
        failed["error"] = json!(if unavailable {
            "This task is unavailable. The saved message was not sent."
        } else {
            "The saved message is unavailable or Claude is busy. Nothing was sent."
        });
        failed
    };
    let settled_seq = set_claude_cache_review(state, thread_id, &settled, now, None)?;
    emit_shell_thread_upserted(state, thread_id, settled_seq);
    Ok(json!({ "sequence": seq }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use uuid::Uuid;

    use super::*;
    use crate::rpc::orchestration::{dispatch_command, replay_events};

    fn test_state() -> Arc<AppState> {
        let path =
            std::env::temp_dir().join(format!("saint-client-cmds-{}.sqlite", Uuid::new_v4()));
        Arc::new(AppState::with_db(None, Some(path)))
    }

    async fn create_thread(state: &Arc<AppState>) -> String {
        let project_id = format!("p-{}", Uuid::new_v4());
        let root = std::env::temp_dir().join(format!("saint-client-root-{}", Uuid::new_v4()));
        dispatch_command(
            state.clone(),
            json!({ "type": "project.create", "commandId": format!("cmd-{}", Uuid::new_v4()),
                    "projectId": project_id, "title": "P", "workspaceRoot": root.to_string_lossy(),
                    "createWorkspaceRootIfMissing": true }),
        )
        .await
        .unwrap();
        let thread_id = format!("t-{}", Uuid::new_v4());
        dispatch_command(
            state.clone(),
            json!({ "type": "thread.create", "commandId": format!("cmd-{}", Uuid::new_v4()),
                    "threadId": thread_id, "projectId": project_id, "title": "T",
                    "branch": null, "worktreePath": null }),
        )
        .await
        .unwrap();
        thread_id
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

    #[tokio::test]
    async fn activity_append_projects_with_its_event_sequence() {
        let state = test_state();
        let thread_id = create_thread(&state).await;
        let result = dispatch_command(
            state.clone(),
            json!({
                "type": "thread.activity.append",
                "commandId": format!("cmd-{}", Uuid::new_v4()),
                "threadId": thread_id,
                "activity": {
                    "id": "act-1", "tone": "info", "kind": "handoff.note",
                    "summary": "Handed off", "payload": { "requestId": "req-9" },
                    "turnId": null, "createdAt": "2026-01-01T00:00:00.000Z"
                },
                "createdAt": "2026-01-01T00:00:00.000Z",
            }),
        )
        .await
        .expect("append");
        let seq = result["sequence"].as_i64().unwrap();
        let events = replay_events(&state, seq - 1, None).unwrap();
        assert_eq!(events[0]["type"], "thread.activity-appended");
        assert_eq!(events[0]["metadata"]["requestId"], "req-9");
        let activities = thread(&state, &thread_id)["activities"].clone();
        let act = activities
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == "act-1")
            .unwrap();
        assert_eq!(act["sequence"], json!(seq));
        assert_eq!(act["sequenceSource"], "orchestration");
        assert_eq!(act["summary"], "Handed off");

        let err = dispatch_command(
            state.clone(),
            json!({ "type": "thread.activity.append", "commandId": format!("cmd-{}", Uuid::new_v4()),
                    "threadId": "t-missing",
                    "activity": { "id": "a", "tone": "info", "kind": "k", "summary": "s",
                                  "payload": null, "turnId": null, "createdAt": "2026-01-01T00:00:00.000Z" } }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.message,
            "Orchestration command invariant failed (thread.activity.append): Thread 't-missing' does not exist for command 'thread.activity.append'."
        );

        dispatch_command(
            state.clone(),
            json!({ "type": "thread.archive", "commandId": format!("cmd-{}", Uuid::new_v4()),
                    "threadId": thread_id }),
        )
        .await
        .unwrap();
        let err = dispatch_command(
            state.clone(),
            json!({ "type": "thread.activity.append", "commandId": format!("cmd-{}", Uuid::new_v4()),
                    "threadId": thread_id, "requireUnarchived": true,
                    "activity": { "id": "a2", "tone": "info", "kind": "k", "summary": "s",
                                  "payload": {}, "turnId": null, "createdAt": "2026-01-01T00:00:00.000Z" } }),
        )
        .await
        .unwrap_err();
        assert!(
            err.message.contains("is already archived"),
            "{}",
            err.message
        );
    }

    #[tokio::test]
    async fn claude_cache_respond_follows_the_decider() {
        let state = test_state();
        let thread_id = create_thread(&state).await;
        let respond = |decision: &str, review_id: &str| {
            json!({ "type": "thread.claude-cache.respond",
                    "commandId": format!("cmd-{}", Uuid::new_v4()),
                    "threadId": thread_id, "messageId": "m-1", "reviewId": review_id,
                    "decision": decision, "createdAt": "2026-01-01T00:00:00.000Z" })
        };
        let err = dispatch_command(state.clone(), respond("continue", "r-1"))
            .await
            .unwrap_err();
        assert_eq!(
            err.message,
            "Orchestration command invariant failed (thread.claude-cache.respond): Command produced no events."
        );

        let review = json!({ "reviewId": "r-1", "messageId": "m-1", "sourceEventSequence": 1,
                             "assessment": {}, "status": "pending",
                             "createdAt": "2026-01-01T00:00:00.000Z" });
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .patch_thread_columns(
                &thread_id,
                &[(
                    "claude_cache_review_json",
                    rusqlite::types::Value::Text(review.to_string()),
                )],
                None,
            )
            .unwrap();
        let mut rx = state.events.orchestration.subscribe();
        dispatch_command(state.clone(), respond("continue", "r-1"))
            .await
            .expect("respond");
        let set = rx.try_recv().unwrap();
        assert_eq!(set["type"], "thread.claude-cache-set");
        assert_eq!(set["payload"]["review"]["status"], "responding");
        let requested = rx.try_recv().unwrap();
        assert_eq!(requested["type"], "thread.claude-cache-response-requested");
        assert_eq!(requested["payload"]["decision"], "continue");
        assert_eq!(requested["payload"]["review"]["status"], "pending");
        let failed = &thread(&state, &thread_id)["claudeCacheReview"];
        assert_eq!(failed["status"], "failed");

        // A failed review can be answered again; cancel clears it.
        dispatch_command(state.clone(), respond("cancel", "r-1"))
            .await
            .expect("cancel");
        assert!(thread(&state, &thread_id)
            .get("claudeCacheReview")
            .is_none());
    }
}
