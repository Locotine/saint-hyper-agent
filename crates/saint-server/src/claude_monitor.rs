//! Monitor events that woke Claude (TypeScript `claudeMonitorEvents.ts`). The stream only
//! carries Claude's reply; the event itself is read back from the session transcript.

use std::{collections::HashSet, path::Path, sync::LazyLock};

use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::{json, Value};

use crate::claude_workflows::Tail;

/// Earlier bytes only hold events of earlier turns.
const TRANSCRIPT_TAIL_BYTES: u64 = 512 * 1024;
const MAX_EVENT_CHARS: usize = 2_000;

static PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:Monitor event:\s*)?(?:Monitor\s+)?").expect("static"));
static ENDED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s+stream ended$").expect("static"));

/// An event that prompted a reply.
#[derive(Debug, PartialEq)]
pub(crate) struct MonitorEvent {
    pub created_at: String,
    pub message: String,
    pub detail: Value,
}

/// How far a session's transcript was read.
pub(crate) struct MonitorEvents {
    /// Older notifications belong to earlier turns.
    since: DateTime<Utc>,
    tail: Option<Tail>,
    seen: HashSet<String>,
}

fn tag<'a>(body: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = body.split_once(&format!("<{name}>"))?;
    Some(rest.split_once(&format!("</{name}>"))?.0)
}

fn cut(text: &str) -> String {
    text.chars().take(MAX_EVENT_CHARS).collect()
}

/// Only Monitor notifications carry `<event>`; other finished work is reported by the stream.
fn parse(text: &str) -> Option<(String, Value)> {
    let body = tag(text, "task-notification")?;
    let task_id = tag(body, "task-id")?.trim();
    let event = tag(body, "event")?;
    if task_id.is_empty() {
        return None;
    }
    let summary = tag(body, "summary").unwrap_or_default().trim();
    let name = PREFIX.replace(summary, "").replacen('"', "", 2);
    let outcome = match tag(body, "status").map(str::trim) {
        Some(status @ ("completed" | "failed" | "stopped")) => status,
        Some("cancelled") => "stopped",
        _ => "updated",
    };
    let lines: Vec<&str> = event.lines().map(str::trim).collect();
    let lines: Vec<&str> = lines.into_iter().filter(|line| !line.is_empty()).collect();
    let parts = [name.clone(), lines.join(" · ")];
    let parts: Vec<String> = parts.into_iter().filter(|part| !part.is_empty()).collect();
    let mut message = parts.join(" — ");
    if message.is_empty() {
        return None;
    }
    if message.chars().count() > MAX_EVENT_CHARS {
        message = message.chars().take(MAX_EVENT_CHARS - 1).collect();
        message.push('…');
    }
    let detail = json!({
        "type": "system",
        "subtype": "monitor_event",
        "task_id": task_id,
        "name": cut(&ENDED.replace(&name, "")),
        "output": cut(event.trim()),
        "outcome": outcome,
    });
    Some((message, detail))
}

impl MonitorEvents {
    pub fn since(since: DateTime<Utc>) -> Self {
        Self {
            since,
            tail: None,
            seen: HashSet::new(),
        }
    }

    /// The events written since the last look, oldest first.
    pub fn read(&mut self, transcript: &Path) -> Vec<MonitorEvent> {
        let tail = self.tail.get_or_insert_with(|| {
            let size = std::fs::metadata(transcript).map_or(0, |meta| meta.len());
            // A line cut in half does not parse and is skipped.
            Tail::growing_from(size.saturating_sub(TRANSCRIPT_TAIL_BYTES))
        });
        let text = tail.read(transcript).unwrap_or_default();
        let lines = text.lines();
        lines
            .filter_map(|line| self.event(&serde_json::from_str(line).ok()?))
            .collect()
    }

    fn event(&mut self, entry: &Value) -> Option<MonitorEvent> {
        if entry["type"] != "user"
            || entry["isSidechain"] == true
            || entry["origin"]["kind"] != "task-notification"
        {
            return None;
        }
        let id = entry["uuid"].as_str()?;
        let at = DateTime::parse_from_rfc3339(entry["timestamp"].as_str()?).ok()?;
        if at < self.since {
            return None;
        }
        let content = &entry["message"]["content"];
        let blocks = content.as_array().into_iter().flatten();
        let said: Vec<&str> = blocks.filter_map(|block| block["text"].as_str()).collect();
        let (message, mut detail) = parse(content.as_str().unwrap_or(&said.join("\n")))?;
        if !self.seen.insert(id.to_string()) {
            return None;
        }
        detail["notificationId"] = json!(id);
        let at = at.with_timezone(&Utc);
        Some(MonitorEvent {
            created_at: at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            message,
            detail,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_read_once_and_only_from_this_turn() {
        let path = std::env::temp_dir().join(format!("saint-mon-{}", uuid::Uuid::new_v4()));
        let line = |id: &str, at: &str, event: &str| {
            let text = format!(
                "<task-notification><task-id>t</task-id><summary>Monitor event: \"build log\"\
                 </summary>{event}</task-notification>"
            );
            json!({ "type": "user", "uuid": id, "timestamp": at, "message": { "content": text },
                "origin": { "kind": "task-notification" } })
        };
        let event = "<event>\n one\n\n two\n</event>";
        let lines = [
            line("old", "2025-01-01T00:00:00Z", event),
            line("a", "2026-01-02T00:00:00Z", event),
            line("a", "2026-01-02T00:00:00Z", event),
            line("shell", "2026-01-02T00:00:00Z", ""),
        ];
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(&path, text).unwrap();
        let since = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap();
        let mut events = MonitorEvents::since(since.with_timezone(&Utc));
        let read = events.read(&path);
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].message, "build log — one · two");
        assert_eq!(read[0].created_at, "2026-01-02T00:00:00.000Z");
        assert_eq!(
            read[0].detail,
            json!({ "type": "system", "subtype": "monitor_event", "task_id": "t",
                "name": "build log", "output": "one\n\n two", "outcome": "updated",
                "notificationId": "a" })
        );
        assert!(events.read(&path).is_empty());
        std::fs::remove_file(&path).unwrap();
    }
}
