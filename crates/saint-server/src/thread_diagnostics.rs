//! Owner-facing thread diagnostic shaping (`server.readThreadDiagnostics`).
//!
//! Port of the TS server's `agentGateway/threadDiagnosticSummary.ts`,
//! `threadDiagnosticTools.ts` and `diagnosticSanitizer.ts`: event pages default to a payload
//! summary without message text, `full` payloads and runtime `includeDetails` go through the
//! diagnostic sanitizer, and consecutive updates of one message are coalesced.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

const MAX_STRING_CHARS: usize = 4_000;
const MAX_ARRAY_ITEMS: usize = 50;
const MAX_OBJECT_KEYS: usize = 50;
const MAX_DEPTH: usize = 12;

const USAGE_COUNTER_KEYS: [&str; 13] = [
    "usedTokens",
    "totalProcessedTokens",
    "maxTokens",
    "inputTokens",
    "cachedInputTokens",
    "outputTokens",
    "reasoningOutputTokens",
    "lastUsedTokens",
    "lastInputTokens",
    "lastCachedInputTokens",
    "lastOutputTokens",
    "lastReasoningOutputTokens",
    "cacheCreationInputTokens",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum UsageContext {
    Event,
    Payload,
    Usage,
    Cumulative,
}

struct Patterns {
    sensitive_key: Regex,
    auth_header: Regex,
    query_secret: Regex,
    assignment_secret: Regex,
    url_credentials: Regex,
    flag_value: Regex,
    env_assignment: Regex,
}

fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| Patterns {
        sensitive_key: Regex::new(r"(?i)(?:authorization|cookie|credential|password|secret|token|api[-_]?key)").unwrap(),
        auth_header: Regex::new(r"(?i)\b((?:authorization|proxy-authorization)\s*:\s*)(?:(?:basic|bearer)\s+)?[^\s,;]+").unwrap(),
        query_secret: Regex::new(r"(?i)([?&](?:access[-_]?token|api[-_]?key|auth|authorization|cookie|credential|password|secret|token)=)[^&#\s]*").unwrap(),
        assignment_secret: Regex::new(r#"(?i)\b((?:access[-_]?token|api[-_]?key|auth|authorization|cookie|credential|password|secret|token)\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\s,;&]+)"#).unwrap(),
        url_credentials: Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://)[^/?#\s]+@").unwrap(),
        flag_value: Regex::new(r#"(?i)(--?(?:api[-_]?key|auth|authorization|key|password|secret|token)(?:=|\s+))(?:"[^"]*"?|'[^']*'?|[^\s'"`]+)+"#).unwrap(),
        env_assignment: Regex::new(r#"(^|[\s;&|()'"])((?:--?(?:e|env|environment|set-?env)=)?)([A-Za-z_][A-Za-z0-9_]*)\+?="#).unwrap(),
    })
}

fn is_sensitive_env_name(name: &str) -> bool {
    const EXACT: [&str; 17] = [
        "API_KEY",
        "APIKEY",
        "ACCESS_TOKEN",
        "AUTH",
        "AUTH_TOKEN",
        "AUTHORIZATION",
        "CREDENTIAL",
        "CREDENTIALS",
        "KEY",
        "MYSQL_PWD",
        "PASS",
        "PASSWORD",
        "PASSPHRASE",
        "PGPASSWORD",
        "REDISCLI_AUTH",
        "SECRET",
        "TOKEN",
    ];
    const SUFFIX: [&str; 13] = [
        "_API_KEY",
        "_APIKEY",
        "_ACCESS_TOKEN",
        "_AUTH",
        "_AUTH_TOKEN",
        "_AUTHORIZATION",
        "_CREDENTIAL",
        "_CREDENTIALS",
        "_KEY",
        "_PASS",
        "_PASSWORD",
        "_PASSPHRASE",
        "_SECRET",
    ];
    let upper = name.to_ascii_uppercase();
    EXACT.contains(&upper.as_str())
        || SUFFIX.iter().any(|s| upper.ends_with(s))
        || upper.ends_with("_TOKEN")
}

/// Process-argument style redaction: a sensitive environment assignment hides the rest of the
/// string (its true boundary is unknowable once quotes are flattened), credentials in URLs and
/// secret-bearing flags are replaced.
pub(crate) fn redact_process_args(value: &str) -> String {
    let p = patterns();
    let mut text = value.to_string();
    if let Some(caps) = p.env_assignment.captures_iter(value).find(|c| {
        let end = c.get(0).map_or(0, |m| m.end());
        let rest = &value[end..];
        is_sensitive_env_name(&c[3])
            || p.url_credentials.find(rest).is_some_and(|m| {
                let start = rest.trim_start_matches(['"', '\'']);
                m.start() == rest.len() - start.len()
            })
    }) {
        let end = caps.get(0).map_or(0, |m| m.end());
        text = format!("{}[redacted]", &value[..end]);
    }
    let text = p.url_credentials.replace_all(&text, "${1}[redacted]@");
    p.flag_value
        .replace_all(&text, "${1}[redacted]")
        .into_owned()
}

pub fn redact_sensitive_string(value: &str) -> String {
    let p = patterns();
    let text = redact_process_args(value);
    let text = p.auth_header.replace_all(&text, "${1}[redacted]");
    let text = p.query_secret.replace_all(&text, "${1}[redacted]");
    p.assignment_secret
        .replace_all(&text, "${1}[redacted]")
        .into_owned()
}

/// `sanitizeDiagnosticValue`: redacts secrets at every level and bounds size and depth.
pub fn sanitize_diagnostic_value(value: &Value) -> Value {
    let usage = (value.get("type").and_then(Value::as_str) == Some("thread.token-usage.updated"))
        .then_some(UsageContext::Event);
    sanitize(value, 0, usage)
}

fn sanitize(value: &Value, depth: usize, usage: Option<UsageContext>) -> Value {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::String(s) => {
            let redacted = redact_sensitive_string(s);
            let count = redacted.chars().count();
            if count <= MAX_STRING_CHARS {
                Value::String(redacted)
            } else {
                let head: String = redacted.chars().take(MAX_STRING_CHARS).collect();
                Value::String(format!(
                    "{head}… [truncated {} chars]",
                    count - MAX_STRING_CHARS
                ))
            }
        }
        _ if depth >= MAX_DEPTH => Value::String("[depth limit]".into()),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .take(MAX_ARRAY_ITEMS)
                .map(|v| sanitize(v, depth + 1, None))
                .collect(),
        ),
        Value::Object(map) => {
            let p = patterns();
            let mut out = Map::new();
            for (key, entry) in map.iter().take(MAX_OBJECT_KEYS) {
                let is_counter =
                    matches!(usage, Some(UsageContext::Usage | UsageContext::Cumulative))
                        && (USAGE_COUNTER_KEYS.contains(&key.as_str())
                            || (key == "tokenAccountingVersion" && entry.as_u64() == Some(1)))
                        && entry.as_u64().is_some();
                let child = match (usage, key.as_str()) {
                    (Some(UsageContext::Event), "payload") => Some(UsageContext::Payload),
                    (Some(UsageContext::Payload), "usage") => Some(UsageContext::Usage),
                    (Some(UsageContext::Usage), "cumulativeUsage") => {
                        Some(UsageContext::Cumulative)
                    }
                    _ => None,
                };
                let v = if p.sensitive_key.is_match(key) && !is_counter {
                    Value::String("[redacted]".into())
                } else {
                    sanitize(entry, depth + 1, child)
                };
                out.insert(key.clone(), v);
            }
            Value::Object(out)
        }
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// `summarizeEventPayload`: keys, turn/state, message metadata and activity kind/summary.
pub fn summarize_event_payload(payload: &Value) -> Value {
    let Some(obj) = payload.as_object() else {
        return Value::Null;
    };
    let mut out = Map::new();
    out.insert(
        "keys".into(),
        Value::Array(
            obj.keys()
                .take(30)
                .map(|k| Value::String(k.clone()))
                .collect(),
        ),
    );
    if let Some(t) = str_field(payload, "turnId") {
        out.insert("turnId".into(), json!(t));
    }
    if let Some(s) = str_field(payload, "state") {
        out.insert("state".into(), json!(s));
    }
    if let Some(message) = payload.get("message").filter(|m| m.is_object()) {
        out.insert(
            "message".into(),
            json!({
                "messageId": str_field(message, "messageId"),
                "role": str_field(message, "role"),
                "textChars": str_field(message, "text").map(|t| t.encode_utf16().count()),
                "isStreaming": message.get("isStreaming").and_then(Value::as_bool),
            }),
        );
    }
    if let Some(activity) = payload.get("activity").filter(|a| a.is_object()) {
        out.insert(
            "activity".into(),
            json!({
                "kind": str_field(activity, "kind"),
                "summary": str_field(activity, "summary"),
            }),
        );
    }
    Value::Object(out)
}

fn event_message_id(event: &Value) -> Option<&str> {
    if str_field(event, "type") != Some("thread.message-sent") {
        return None;
    }
    let payload = event.get("payload")?;
    match payload.get("message") {
        Some(m) if m.is_object() => str_field(m, "messageId"),
        _ => str_field(payload, "messageId"),
    }
}

/// One logical event: the newest row of a run of consecutive updates to one message.
pub struct EventGroup<'a> {
    pub event: &'a Value,
    pub count: usize,
    pub oldest_sequence: i64,
}

/// TypeScript `groupDiagnosticEvents`: coalesces consecutive updates of one message,
/// never across an intervening event.
pub fn group_events(rows_newest_first: &[Value]) -> Vec<EventGroup<'_>> {
    let mut groups: Vec<EventGroup<'_>> = Vec::new();
    for row in rows_newest_first {
        let sequence = row["sequence"].as_i64().unwrap_or(0);
        if let (Some(id), Some(last)) = (event_message_id(row), groups.last_mut()) {
            if event_message_id(last.event) == Some(id) {
                last.count += 1;
                last.oldest_sequence = last.oldest_sequence.min(sequence);
                continue;
            }
        }
        groups.push(EventGroup {
            event: row,
            count: 1,
            oldest_sequence: sequence,
        });
    }
    groups
}

/// Shapes newest-first journal rows (with raw `payload`) into the TS event page, oldest first.
pub fn shape_events(rows_newest_first: &[Value], payload_mode: &str) -> Vec<Value> {
    let groups = group_events(rows_newest_first);
    let mut out: Vec<Value> = groups
        .into_iter()
        .map(
            |EventGroup {
                 event: row, count, ..
             }| {
                let mut e = json!({
                    "sequence": row.get("sequence").cloned().unwrap_or(Value::Null),
                    "eventId": row.get("eventId").cloned().unwrap_or(Value::Null),
                    "type": row.get("type").cloned().unwrap_or(Value::Null),
                    "occurredAt": row.get("occurredAt").cloned().unwrap_or(Value::Null),
                    "commandId": row.get("commandId").cloned().unwrap_or(Value::Null),
                    "causationEventId": row.get("causationEventId").cloned().unwrap_or(Value::Null),
                    "correlationId": row.get("correlationId").cloned().unwrap_or(Value::Null),
                });
                if event_message_id(row).is_some() && count > 1 {
                    e["coalescedEventCount"] = json!(count);
                }
                let payload = row.get("payload").unwrap_or(&Value::Null);
                match payload_mode {
                    "none" => {}
                    "full" => e["payload"] = sanitize_diagnostic_value(payload),
                    _ => e["payload"] = summarize_event_payload(payload),
                }
                e
            },
        )
        .collect();
    out.reverse();
    out
}

/// Shapes newest-first runtime rows (`{sequence, eventId, event, ...}`) into the TS page.
pub fn shape_runtime_events(rows_newest_first: &[Value], include_details: bool) -> Vec<Value> {
    let mut out: Vec<Value> = rows_newest_first
        .iter()
        .map(|row| {
            let event = row.get("event").unwrap_or(&Value::Null);
            let pick = |key: &str| event.get(key).cloned().filter(|v| !v.is_null());
            let mut e = json!({
                "sequence": row.get("sequence").cloned().unwrap_or(Value::Null),
                "eventId": pick("eventId").or_else(|| row.get("eventId").cloned()).unwrap_or(Value::Null),
                "type": pick("type").or_else(|| row.get("eventType").cloned()).unwrap_or(Value::Null),
                "provider": pick("provider").unwrap_or(Value::Null),
                "turnId": pick("turnId").or_else(|| row.get("turnId").cloned()).unwrap_or(Value::Null),
                "itemId": pick("itemId").unwrap_or(Value::Null),
                "requestId": pick("requestId").unwrap_or(Value::Null),
                "createdAt": pick("createdAt").or_else(|| row.get("persistedAt").cloned()).unwrap_or(Value::Null),
            });
            if include_details {
                e["detail"] = sanitize_diagnostic_value(event);
            }
            e
        })
        .collect();
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_mode_omits_message_text() {
        let rows = vec![
            json!({"sequence": 3, "eventId": "e3", "type": "thread.message-sent", "occurredAt": "t03",
                   "commandId": null, "causationEventId": null, "correlationId": null,
                   "payload": {"threadId": "th", "message": {"messageId": "m1", "role": "assistant", "text": "secret reply", "isStreaming": false}}}),
            json!({"sequence": 2, "eventId": "e2", "type": "thread.message-sent", "occurredAt": "t02",
                   "payload": {"message": {"messageId": "m1", "role": "assistant", "text": "secret", "isStreaming": true}}}),
            json!({"sequence": 1, "eventId": "e1", "type": "thread.activity-appended", "occurredAt": "t01",
                   "payload": {"turnId": "u1", "activity": {"kind": "tool", "summary": "Ran ls", "detail": "x"}}}),
        ];
        let shaped = shape_events(&rows, "summary");
        assert_eq!(shaped.len(), 2);
        assert_eq!(shaped[0]["sequence"], 1);
        assert_eq!(
            shaped[0]["payload"]["activity"],
            json!({"kind": "tool", "summary": "Ran ls"})
        );
        assert_eq!(shaped[0]["payload"]["turnId"], "u1");
        assert_eq!(shaped[1]["sequence"], 3);
        assert_eq!(shaped[1]["coalescedEventCount"], 2);
        assert_eq!(shaped[1]["payload"]["message"]["textChars"], 12);
        assert!(!shaped.iter().any(|e| e.to_string().contains("secret")));

        let none = shape_events(&rows, "none");
        assert!(none[0].get("payload").is_none());
    }

    #[test]
    fn full_mode_sanitizes_secrets_and_bounds_strings() {
        let rows = vec![
            json!({"sequence": 1, "eventId": "e", "type": "x", "payload": {
                "apiKey": "sk-1", "command": "curl -H 'Authorization: Bearer abc' https://u:p@host/x?token=zzz --password hunter2",
                "env": "FOO=1 OPENAI_API_KEY=sk-abc rest", "long": "a".repeat(4_010)
            }}),
        ];
        let payload = &shape_events(&rows, "full")[0]["payload"];
        assert_eq!(payload["apiKey"], "[redacted]");
        let cmd = payload["command"].as_str().unwrap();
        assert!(
            !cmd.contains("abc")
                && !cmd.contains("u:p@")
                && !cmd.contains("zzz")
                && !cmd.contains("hunter2"),
            "{cmd}"
        );
        assert_eq!(payload["env"], "FOO=1 OPENAI_API_KEY=[redacted]");
        assert!(payload["long"]
            .as_str()
            .unwrap()
            .ends_with("[truncated 10 chars]"));
    }

    #[test]
    fn usage_counters_survive_but_other_tokens_are_redacted() {
        let event = json!({"type": "thread.token-usage.updated", "payload": {"usage": {"inputTokens": 5, "cumulativeUsage": {"outputTokens": 7}}, "token": "t"}});
        let s = sanitize_diagnostic_value(&event);
        assert_eq!(s["payload"]["usage"]["inputTokens"], 5);
        assert_eq!(s["payload"]["usage"]["cumulativeUsage"]["outputTokens"], 7);
        assert_eq!(s["payload"]["token"], "[redacted]");
        let plain = sanitize_diagnostic_value(&json!({"inputTokens": 5}));
        assert_eq!(plain["inputTokens"], "[redacted]");
    }

    #[test]
    fn runtime_rows_hide_event_body_without_details() {
        let rows = vec![
            json!({"sequence": 9, "eventId": "r9", "eventType": "content.delta", "turnId": "u",
            "persistedAt": "p", "event": {"eventId": "r9", "type": "content.delta", "provider": "codex", "createdAt": "c", "payload": {"delta": "hello"}}}),
        ];
        let bare = shape_runtime_events(&rows, false);
        assert_eq!(bare[0]["provider"], "codex");
        assert_eq!(bare[0]["createdAt"], "c");
        assert!(bare[0].get("detail").is_none());
        assert!(!bare[0].to_string().contains("hello"));
        let detailed = shape_runtime_events(&rows, true);
        assert_eq!(detailed[0]["detail"]["payload"]["delta"], "hello");
    }
}
