//! Records what providers report in the runtime journal (TypeScript
//! `providerRuntimeEventIngress.ts`): the canonical events of
//! `packages/contracts/src/providerRuntime.ts`, derived where Rust publishes a thread activity
//! or a message. `saint_read_thread_runtime_events` and `server.readThreadDiagnostics` read it,
//! and the gateway checks it before it calls a child run finished.
//!
//! Assistant text and reasoning are recorded once per finished block, not once per chunk.

use std::sync::LazyLock;

use regex::Regex;
use saint_sqlite::{repo_runtime_events::NewRuntimeEvent, SqliteStore};
use serde_json::{json, Map, Value};
use uuid::Uuid;

const MAX_EVENT_BYTES: usize = 2 * 1024 * 1024;
const MAX_STRING_BYTES: usize = 64 * 1024;

/// One canonical event before it gets its id, source and thread.
#[derive(Debug, Default, PartialEq)]
struct RuntimeEvent {
    kind: &'static str,
    item_id: Option<String>,
    request_id: Option<String>,
    payload: Value,
}

impl RuntimeEvent {
    fn new(kind: &'static str, payload: Value) -> Self {
        Self {
            kind,
            payload,
            ..Self::default()
        }
    }
}

/// Records the event behind a published activity, if it stands for one.
pub(crate) fn record_activity(
    db: &SqliteStore,
    thread_id: &str,
    turn_id: Option<&str>,
    created_at: &str,
    kind: &str,
    summary: &str,
    payload: &Value,
) {
    if let Some(event) = activity_event(kind, summary, payload) {
        append(db, thread_id, turn_id, created_at, event);
    }
}

pub(crate) fn record_turn_started(
    db: &SqliteStore,
    thread_id: &str,
    turn_id: &str,
    created_at: &str,
    model: Option<&str>,
) {
    let payload = model.map_or_else(|| json!({}), |model| json!({ "model": model }));
    let event = RuntimeEvent::new("turn.started", payload);
    append(db, thread_id, Some(turn_id), created_at, event);
}

/// Must run before the turn row settles: readers take a settled run whose journal has no
/// terminal event for one that did not finish.
pub(crate) fn record_turn_completed(
    db: &SqliteStore,
    thread_id: &str,
    turn_id: &str,
    created_at: &str,
    payload: &Value,
) {
    let mut payload = payload.clone();
    if let Some(fields) = payload.as_object_mut() {
        fields.remove("provider");
    }
    let event = RuntimeEvent::new("turn.completed", payload);
    append(db, thread_id, Some(turn_id), created_at, event);
}

/// Records a finished assistant message.
pub(crate) fn record_message(
    db: &SqliteStore,
    thread_id: &str,
    turn_id: &str,
    created_at: &str,
    message_id: &str,
    text: &str,
) {
    let mut event = RuntimeEvent::new(
        "item.completed",
        json!({ "itemType": "assistant_message", "status": "completed", "detail": text }),
    );
    event.item_id = Some(message_id.to_string());
    append(db, thread_id, Some(turn_id), created_at, event);
}

pub(crate) fn record_proposed_plan(
    db: &SqliteStore,
    thread_id: &str,
    turn_id: &str,
    created_at: &str,
    markdown: &str,
) {
    let payload = json!({ "planMarkdown": markdown });
    let event = RuntimeEvent::new("turn.proposed.completed", payload);
    append(db, thread_id, Some(turn_id), created_at, event);
}

/// Records the settings a running provider session was switched to.
pub(crate) fn record_configured(
    db: &SqliteStore,
    thread_id: &str,
    created_at: &str,
    config: Value,
) {
    let event = RuntimeEvent::new("session.configured", json!({ "config": config }));
    append(db, thread_id, None, created_at, event);
}

/// Records that a provider process started, was configured and is ready.
pub(crate) fn record_session_ready(
    db: &SqliteStore,
    thread_id: &str,
    created_at: &str,
    config: Value,
) {
    let started = RuntimeEvent::new("session.started", json!({}));
    append(db, thread_id, None, created_at, started);
    record_configured(db, thread_id, created_at, config);
    let ready = RuntimeEvent::new("session.state.changed", json!({ "state": "ready" }));
    append(db, thread_id, None, created_at, ready);
}

fn text(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn activity_event(kind: &str, summary: &str, payload: &Value) -> Option<RuntimeEvent> {
    let without = |keys: &[&str]| {
        let mut fields = payload.as_object().cloned().unwrap_or_default();
        fields.retain(|key, _| !keys.contains(&key.as_str()));
        Value::Object(fields)
    };
    Some(match kind {
        "tool.started" => tool_event("item.started", payload),
        "tool.updated" => tool_event("item.updated", payload),
        "tool.completed" => tool_event("item.completed", payload),
        // A reasoning row is updated in place while it streams; only its last state counts.
        crate::provider_runtime::REASONING_ACTIVITY_KIND
            if summary == crate::provider_runtime::REASONING_ACTIVITY_SUMMARY
                && payload["status"] != "inProgress" =>
        {
            let mut event = RuntimeEvent::new(
                "item.completed",
                json!({ "itemType": "reasoning", "status": payload["status"], "detail": payload["detail"] }),
            );
            event.item_id = text(&payload["data"]["toolCallId"]);
            event
        }
        "task.started" => RuntimeEvent::new("task.started", renamed(payload, "description")),
        "task.progress" if payload["taskId"].is_string() => {
            RuntimeEvent::new("task.progress", without(&["detail"]))
        }
        "task.updated" => RuntimeEvent::new("task.updated", renamed(payload, "error")),
        "task.completed" => RuntimeEvent::new("task.completed", renamed(payload, "summary")),
        "tool.summary" => {
            let mut fields = json!({ "summary": payload["detail"] });
            if let Some(ids) = payload["data"].get("precedingToolUseIds") {
                fields["precedingToolUseIds"] = ids.clone();
            }
            RuntimeEvent::new("tool.summary", fields)
        }
        "context-compaction" if payload["state"].is_string() => {
            RuntimeEvent::new("thread.state.changed", payload.clone())
        }
        "context-compaction" => RuntimeEvent::new(
            if payload["status"] == "inProgress" {
                "item.updated"
            } else {
                "item.completed"
            },
            without(&["detail"]),
        ),
        "model.rerouted" => RuntimeEvent::new("model.rerouted", renamed(payload, "reason")),
        "account.rate-limits.updated" => RuntimeEvent::new(
            "account.rate-limits.updated",
            json!({ "rateLimits": without(&["provider"]) }),
        ),
        "context-window.updated" if payload["usedTokens"].is_number() => RuntimeEvent::new(
            "thread.token-usage.updated",
            json!({ "usage": without(&["provider", "usageSessionId", "usage"]) }),
        ),
        "fast-mode.state" => RuntimeEvent::new(
            "session.configured",
            json!({ "config": { "fastMode": payload } }),
        ),
        "runtime.error" | "runtime.warning" => RuntimeEvent::new(
            if kind == "runtime.error" {
                "runtime.error"
            } else {
                "runtime.warning"
            },
            json!({ "message": text(&json!(summary))? }),
        ),
        "approval.requested" => {
            let mut opened = json!({
                "requestType": payload["requestType"],
                "args": without(&["requestId", "requestKind", "requestType", "detail"]),
            });
            if let Some(detail) = text(&payload["detail"]) {
                opened["detail"] = json!(detail);
            }
            request_event("request.opened", payload, opened)
        }
        "approval.resolved" => request_event(
            "request.resolved",
            payload,
            json!({ "requestType": payload["requestType"], "decision": payload["decision"] }),
        ),
        "user-input.requested" => request_event(
            "user-input.requested",
            payload,
            json!({ "questions": payload["questions"] }),
        ),
        "user-input.resolved" => request_event(
            "user-input.resolved",
            payload,
            json!({ "answers": payload["answers"] }),
        ),
        _ => return None,
    })
}

/// The payload with its `detail` under the name the event gives it.
fn renamed(payload: &Value, name: &str) -> Value {
    let mut fields = payload.as_object().cloned().unwrap_or_default();
    if let Some(detail) = fields.remove("detail") {
        fields.insert(name.into(), detail);
    }
    Value::Object(fields)
}

fn request_event(kind: &'static str, activity: &Value, payload: Value) -> RuntimeEvent {
    let mut event = RuntimeEvent::new(kind, payload);
    event.request_id = text(&activity["requestId"]);
    event
}

fn tool_event(kind: &'static str, payload: &Value) -> RuntimeEvent {
    let mut event = RuntimeEvent::new(kind, payload.clone());
    event.item_id = crate::tool_rows::call_id(payload).map(ToString::to_string);
    event
}

fn append(
    db: &SqliteStore,
    thread_id: &str,
    turn_id: Option<&str>,
    created_at: &str,
    event: RuntimeEvent,
) {
    let Ok(Some((provider, instance))) = db.runtime_event_source(thread_id) else {
        return;
    };
    let event_id = Uuid::new_v4().to_string();
    let build = |kind: &str, payload: Value| {
        let mut out = json!({
            "eventId": event_id, "provider": provider, "threadId": thread_id,
            "createdAt": created_at, "type": kind, "payload": payload,
        });
        for (key, value) in [
            ("providerInstanceId", instance.as_deref()),
            ("turnId", turn_id),
            ("itemId", event.item_id.as_deref()),
            ("requestId", event.request_id.as_deref()),
        ] {
            if let Some(value) = value {
                out[key] = json!(value);
            }
        }
        out
    };
    let mut kind = event.kind;
    let mut json = build(kind, bounded(&event.payload, usize::MAX)).to_string();
    if json.len() > MAX_EVENT_BYTES {
        json = build(kind, bounded(&event.payload, MAX_STRING_BYTES)).to_string();
    }
    if json.len() > MAX_EVENT_BYTES {
        kind = "runtime.warning";
        let message = format!(
            "Saint did not record a {} event that is too large.",
            event.kind
        );
        json = build(kind, json!({ "message": message })).to_string();
    }
    let written = db.append_runtime_event(&NewRuntimeEvent {
        event_id: &event_id,
        thread_id,
        turn_id,
        event_type: kind,
        event_json: &json,
        persisted_at: created_at,
    });
    if let Err(error) = written {
        tracing::warn!(thread_id, kind, %error, "Could not record a provider runtime event");
    }
}

static IMAGE_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^data:(image/[a-zA-Z0-9.+-]+)(?:;base64)?,").expect("static pattern")
});

/// A copy without image bodies (TypeScript `stripDiagnosticImages`) and with long strings cut.
fn bounded(value: &Value, max_string: usize) -> Value {
    match value {
        Value::Object(fields) => {
            let image = fields.get("type").is_some_and(|kind| {
                kind == "image"
                    || (kind == "base64"
                        && fields
                            .get("media_type")
                            .and_then(Value::as_str)
                            .is_some_and(|media| media.starts_with("image/")))
            });
            let mut out = Map::new();
            for (key, child) in fields {
                match child {
                    Value::String(data) if image && key == "data" => {
                        let padding = data
                            .bytes()
                            .rev()
                            .take(2)
                            .take_while(|b| *b == b'=')
                            .count();
                        out.insert("saintImageOmitted".into(), json!(true));
                        out.insert("encodedLength".into(), json!(data.len()));
                        out.insert(
                            "byteLength".into(),
                            json!((data.len() * 3 / 4).saturating_sub(padding)),
                        );
                    }
                    Value::String(url)
                        if matches!(key.as_str(), "url" | "image_url" | "imageUrl")
                            && IMAGE_URL.is_match(url) =>
                    {
                        let mime = IMAGE_URL.captures(url).map(|found| found[1].to_string());
                        out.insert(
                            key.clone(),
                            json!({ "saintImageOmitted": true, "encodedLength": url.len(), "mimeType": mime }),
                        );
                    }
                    _ => {
                        out.insert(key.clone(), bounded(child, max_string));
                    }
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => items.iter().map(|item| bounded(item, max_string)).collect(),
        Value::String(text) if text.len() > max_string => {
            let mut end = max_string;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            json!(format!("{}... [truncated]", &text[..end]))
        }
        _ => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_settled_reasoning_and_real_usage_are_recorded() {
        let reasoning = |status: &str| {
            activity_event(
                "task.progress",
                "Reasoning trace",
                &json!({ "status": status, "detail": "why", "data": { "toolCallId": "r" } }),
            )
        };
        assert_eq!(reasoning("inProgress"), None);
        assert_eq!(
            reasoning("completed").unwrap().item_id.as_deref(),
            Some("r")
        );
        assert_eq!(
            activity_event(
                "context-window.updated",
                "",
                &json!({ "provider": "codex" })
            ),
            None
        );
        let usage = activity_event(
            "context-window.updated",
            "",
            &json!({ "usedTokens": 5, "provider": "codex", "usageSessionId": "s" }),
        );
        assert_eq!(
            usage.unwrap().payload,
            json!({ "usage": { "usedTokens": 5 } })
        );
        assert_eq!(activity_event("checkpoint.captured", "", &json!({})), None);
    }

    #[test]
    fn image_bodies_and_long_strings_are_left_out() {
        let value = json!({
            "source": { "type": "base64", "media_type": "image/png", "data": "QUJD" },
            "url": "data:image/png;base64,QUJD",
            "text": "é".repeat(10),
        });
        let out = bounded(&value, 5);
        assert_eq!(
            out["source"],
            json!({ "type": "base6... [truncated]", "media_type": "image... [truncated]",
                "saintImageOmitted": true, "encodedLength": 4, "byteLength": 3 })
        );
        assert_eq!(out["url"]["mimeType"], "image/png");
        assert_eq!(out["text"], "éé... [truncated]");
    }

    // The provider fixture is a Unix script.
    #[cfg(unix)]
    #[test]
    fn a_tool_result_keeps_the_type_of_the_call_it_answers() {
        let f = crate::rpc::orchestration::claude_live::tests::fixture();
        let thread = crate::rpc::orchestration::claude_live::tests::THREAD;
        let at = "2026-12-22T00:00:00.000Z";
        {
            let db = f.state.db.as_ref().unwrap().lock().unwrap();
            let record = |kind: &str, summary: &str, payload: Value| {
                record_activity(&db, thread, Some("turn"), at, kind, summary, &payload)
            };
            record(
                "tool.started",
                "Command run started",
                json!({ "itemType": "command_execution", "data": { "toolCallId": "u1" } }),
            );
            record(
                "tool.updated",
                "Command run",
                json!({ "itemType": "command_execution", "data": { "toolCallId": "u1" } }),
            );
            record(
                "tool.completed",
                "Command run",
                json!({ "itemType": "command_execution", "data": { "toolCallId": "u1" } }),
            );
            record(
                "approval.requested",
                "ls",
                crate::provider_requests::approval_requested(
                    "r",
                    "command_execution_approval",
                    Some("ls"),
                    &json!({}),
                ),
            );
            let huge: Vec<String> = (0..3).map(|_| "x".repeat(MAX_EVENT_BYTES)).collect();
            record(
                "tool.started",
                "Big",
                json!({ "itemType": "dynamic_tool_call", "data": { "input": huge } }),
            );
            let many = vec!["x".repeat(MAX_STRING_BYTES); 64];
            record(
                "tool.started",
                "Bigger",
                json!({ "itemType": "dynamic_tool_call", "data": { "input": many } }),
            );
        }
        let journal = f.journal();
        let types: Vec<&Value> = journal.iter().map(|e| &e["type"]).take(3).collect();
        assert_eq!(types, ["item.started", "item.updated", "item.completed"]);
        assert_eq!(journal[0]["itemId"], "u1");
        assert_eq!(journal[0]["provider"], "claudeAgent");
        assert_eq!(journal[3]["requestId"], "r");
        assert!(journal[4].to_string().len() < MAX_EVENT_BYTES);
        assert_eq!(journal[4]["type"], "item.started");
        assert_eq!(journal[5]["type"], "runtime.warning");
    }
}
