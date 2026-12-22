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

const IMAGE_TOOLS: [&str; 3] = ["image_gen", "image_edit", "generate_image"];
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
    if let Some(mut event) = activity_event(kind, summary, payload) {
        if event.kind == "item.completed" && event.payload["itemType"].is_null() {
            // Claude's tool results carry only the id of the call they answer.
            let started = event
                .item_id
                .as_deref()
                .and_then(|id| db.runtime_item_type(thread_id, id).ok().flatten());
            event.payload["itemType"] = json!(started.as_deref().unwrap_or("dynamic_tool_call"));
        }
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
        "tool.started" | "tool.completed" => tool_event(kind == "tool.completed", summary, payload),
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

fn request_event(kind: &'static str, activity: &Value, payload: Value) -> RuntimeEvent {
    let mut event = RuntimeEvent::new(kind, payload);
    event.request_id = text(&activity["requestId"]);
    event
}

/// Tool activities carry each provider's own item: Claude's tool use, an ACP tool call, or a
/// Codex item.
fn tool_event(completed: bool, summary: &str, item: &Value) -> RuntimeEvent {
    let native_type = item["type"].as_str();
    let item_type = if let Some(tool) = item["toolName"].as_str() {
        Some(claude_item_type(tool))
    } else if item["sessionUpdate"].is_string() || item["toolCallId"].is_string() {
        // An update may leave the kind out; the call that opened the item had it.
        match item["kind"].as_str() {
            None if completed => None,
            kind => Some(acp_item_type(kind)),
        }
    } else {
        native_type.map(codex_item_type)
    };
    let failed = item["isError"] == true
        || matches!(item["status"].as_str(), Some("failed" | "error"))
        || item["exitCode"].as_i64().is_some_and(|code| code != 0);
    let status = match (completed, item["status"].as_str()) {
        (false, _) => "inProgress",
        (true, Some("declined")) => "declined",
        (true, _) if failed => "failed",
        (true, _) => "completed",
    };
    let mut payload = json!({ "itemType": item_type, "status": status, "data": item });
    if let Some(title) = text(&json!(summary)) {
        payload["title"] = json!(title);
    }
    let mut event = RuntimeEvent::new(
        if completed {
            "item.completed"
        } else {
            "item.started"
        },
        payload,
    );
    event.item_id = ["toolUseId", "toolCallId", "id"]
        .iter()
        .find_map(|key| text(&item[*key]));
    event
}

/// TypeScript `classifyToolItemType`.
pub(crate) fn claude_item_type(tool: &str) -> &'static str {
    let name = tool.to_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|part| name.contains(part));
    let native = name
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
        .filter(|(server, _)| !server.is_empty())
        .map_or(name.as_str(), |(_, tool)| tool);
    if IMAGE_TOOLS.contains(&native.trim()) {
        "image_generation"
    } else if has(&["todo"])
        || matches!(
            name.as_str(),
            "taskcreate" | "taskupdate" | "taskget" | "tasklist"
        )
    {
        "plan"
    } else if name == "task" || has(&["agent"]) {
        "collab_agent_tool_call"
    } else if has(&["bash", "command", "shell", "terminal"]) {
        "command_execution"
    } else if has(&[
        "edit", "write", "file", "patch", "replace", "create", "delete",
    ]) {
        "file_change"
    } else if has(&["mcp"]) {
        "mcp_tool_call"
    } else if has(&["websearch", "web search"]) {
        "web_search"
    } else if has(&["image"]) {
        "image_view"
    } else {
        "dynamic_tool_call"
    }
}

/// TypeScript `canonicalItemTypeFromAcpToolKind`.
fn acp_item_type(kind: Option<&str>) -> &'static str {
    match kind {
        Some("execute") => "command_execution",
        Some("edit" | "delete" | "move") => "file_change",
        Some("fetch") => "web_search",
        _ => "dynamic_tool_call",
    }
}

/// TypeScript `toCanonicalItemType`, for the item types that become tool activities.
fn codex_item_type(raw: &str) -> &'static str {
    let name: String = raw
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_lowercase();
    let has = |part: &str| name.contains(part);
    if has("imagegeneration") {
        "image_generation"
    } else if has("plan") || has("todo") {
        "plan"
    } else if has("command") {
        "command_execution"
    } else if has("filechange") || has("patch") || has("edit") {
        "file_change"
    } else if has("mcp") {
        "mcp_tool_call"
    } else if has("dynamictool") {
        "dynamic_tool_call"
    } else if has("collab") {
        "collab_agent_tool_call"
    } else if has("websearch") {
        "web_search"
    } else if has("image") {
        "image_view"
    } else {
        "unknown"
    }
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
    fn tools_get_the_item_type_of_their_provider() {
        let kind = |payload: Value| {
            activity_event("tool.started", "Tool", &payload)
                .unwrap()
                .payload["itemType"]
                .clone()
        };
        for (tool, expected) in [
            ("Bash", "command_execution"),
            ("Edit", "file_change"),
            ("TodoWrite", "plan"),
            ("Task", "collab_agent_tool_call"),
            ("mcp__saint__saint_code_read", "mcp_tool_call"),
            ("mcp__x__image_gen", "image_generation"),
            ("WebSearch", "web_search"),
            ("Read", "dynamic_tool_call"),
        ] {
            assert_eq!(
                kind(json!({ "toolName": tool, "toolUseId": "u" })),
                expected,
                "{tool}"
            );
        }
        assert_eq!(
            kind(json!({ "sessionUpdate": "tool_call", "toolCallId": "c", "kind": "execute" })),
            "command_execution"
        );
        for (native, expected) in [
            ("commandExecution", "command_execution"),
            ("file_change", "file_change"),
            ("mcpToolCall", "mcp_tool_call"),
            ("webSearch", "web_search"),
        ] {
            assert_eq!(
                kind(json!({ "type": native, "id": "i" })),
                expected,
                "{native}"
            );
        }
    }

    #[test]
    fn finished_tools_report_how_they_ended() {
        let status = |payload: Value| {
            activity_event("tool.completed", "Tool", &payload)
                .unwrap()
                .payload["status"]
                .clone()
        };
        assert_eq!(
            status(json!({ "toolUseId": "u", "isError": false })),
            "completed"
        );
        assert_eq!(
            status(json!({ "toolUseId": "u", "isError": true })),
            "failed"
        );
        assert_eq!(
            status(json!({ "type": "fileChange", "status": "declined" })),
            "declined"
        );
        assert_eq!(
            status(json!({ "type": "commandExecution", "exitCode": 2 })),
            "failed"
        );
    }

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
                "Ran ls",
                json!({ "toolName": "Bash", "input": { "command": "ls" }, "toolUseId": "u1" }),
            );
            record(
                "tool.completed",
                "Tool completed",
                json!({ "toolUseId": "u1", "isError": false }),
            );
            record(
                "tool.completed",
                "Tool completed",
                json!({ "toolUseId": "lost", "isError": true }),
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
                json!({ "toolName": "Read", "input": huge, "toolUseId": "u2" }),
            );
            let many = vec!["x".repeat(MAX_STRING_BYTES); 64];
            record(
                "tool.started",
                "Bigger",
                json!({ "toolName": "Read", "input": many, "toolUseId": "u3" }),
            );
        }
        let journal = f.journal();
        let types: Vec<&Value> = journal
            .iter()
            .map(|e| &e["payload"]["itemType"])
            .take(3)
            .collect();
        assert_eq!(
            types,
            [
                "command_execution",
                "command_execution",
                "dynamic_tool_call"
            ]
        );
        assert_eq!(journal[0]["itemId"], "u1");
        assert_eq!(journal[0]["provider"], "claudeAgent");
        assert_eq!(journal[3]["requestId"], "r");
        assert!(journal[4].to_string().len() < MAX_EVENT_BYTES);
        assert_eq!(journal[4]["type"], "item.started");
        assert_eq!(journal[5]["type"], "runtime.warning");
    }
}
