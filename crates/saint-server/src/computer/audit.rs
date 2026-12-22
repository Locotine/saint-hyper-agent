//! The log of what agents did with the computer (TypeScript `computerAuditLog.ts`), read by
//! `rpc/computer_audit.rs`. What was typed or copied is never written, only its size.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

use serde_json::{json, Map, Value};

const FILE: &str = "computer-audit.jsonl";
const MAX_ENTRIES: usize = 10_000;
const MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_STRING: usize = 256;
const MAX_ITEMS: usize = 64;
const SENSITIVE: &[&str] = &[
    "text",
    "value",
    "prompt_text",
    "arguments",
    "files",
    "image_path",
    "file_path",
    "clipboard",
    "contents",
    "data",
    "payload",
];

pub(crate) struct Entry<'a> {
    pub tool: &'a str,
    pub thread_id: &'a str,
    pub turn_id: Option<&'a str>,
    pub args: &'a Value,
    pub effect: &'a str,
    pub code: Option<&'a str>,
}

/// How many entries the file holds, once it was counted.
#[derive(Default)]
pub(super) struct AuditLog(Mutex<Option<usize>>);

impl AuditLog {
    /// Evidence must never fail the action it records, so a write error is only logged.
    pub fn record(&self, state_dir: &Path, entry: Entry<'_>) {
        let mut line = json!({
            "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "tool": entry.tool,
            "threadId": entry.thread_id,
            "args": summarize(entry.args),
            "effect": entry.effect,
        });
        for (key, value) in [("turnId", entry.turn_id), ("code", entry.code)] {
            if let Some(value) = value {
                line[key] = json!(value);
            }
        }
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(error) = append(&state_dir.join(FILE), &line.to_string(), &mut entries) {
            tracing::warn!(%error, "Computer activity could not be recorded");
        }
    }
}

fn append(path: &Path, line: &str, entries: &mut Option<usize>) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path)?;
    let mut size = file.metadata()?.len();
    let mut torn = false;
    if entries.is_none() || size > MAX_BYTES {
        let (count, ends_in_line) = count_lines(&mut file, size)?;
        torn = !ends_in_line;
        *entries = Some(count);
    }
    let text = format!("{}{line}\n", if torn { "\n" } else { "" });
    file.write_all(text.as_bytes())?;
    size += text.len() as u64;
    let count = entries.unwrap_or(0) + 1;
    *entries = Some(count);
    if count > MAX_ENTRIES || size > MAX_BYTES {
        *entries = Some(keep_newest_half(path, &mut file, size)?);
    }
    Ok(())
}

fn tail(file: &mut std::fs::File, size: u64, bytes: u64) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(size.saturating_sub(bytes)))?;
    let mut buffer = Vec::new();
    file.take(bytes).read_to_end(&mut buffer)?;
    Ok(buffer)
}

fn count_lines(file: &mut std::fs::File, size: u64) -> std::io::Result<(usize, bool)> {
    let bytes = tail(file, size, MAX_BYTES)?;
    let lines = bytes.iter().filter(|&&byte| byte == b'\n').count();
    Ok((lines, bytes.last().map_or(true, |&byte| byte == b'\n')))
}

fn keep_newest_half(path: &Path, file: &mut std::fs::File, size: u64) -> std::io::Result<usize> {
    let bytes = tail(file, size, MAX_BYTES / 2)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.lines().collect();
    if size > bytes.len() as u64 && !lines.is_empty() {
        // The first line is probably cut.
        lines.remove(0);
    }
    let kept = &lines[lines.len().saturating_sub(MAX_ENTRIES / 2)..];
    let mut contents = kept.join("\n");
    contents.push('\n');
    crate::keybindings::write_file_atomically(path, contents.as_bytes())?;
    Ok(kept.len())
}

fn cut(text: &str) -> String {
    text.chars().take(MAX_STRING).collect()
}

/// The shape of a call's arguments: sizes only for whatever can hold the user's content.
pub(super) fn summarize(args: &Value) -> Value {
    let Some(args) = args.as_object() else {
        return json!({});
    };
    let summary: Map<String, Value> = args
        .iter()
        .filter(|(_, value)| !value.is_null())
        .map(|(key, value)| (key.clone(), summarize_value(key, value, true)))
        .collect();
    Value::Object(summary)
}

fn summarize_value(key: &str, value: &Value, outer: bool) -> Value {
    let sensitive = SENSITIVE.contains(&key);
    match value {
        Value::String(text) if sensitive => json!({ "chars": text.chars().count() }),
        Value::String(text) => json!(cut(text)),
        Value::Array(items) if sensitive => json!({ "items": items.len() }),
        Value::Array(items) if outer => {
            let items = items.iter().take(MAX_ITEMS);
            items.map(|item| summarize_value("", item, false)).collect()
        }
        Value::Object(fields) if outer => {
            let fields = fields.iter();
            let fields: Map<String, Value> = fields
                .map(|(key, value)| (key.clone(), summarize_value(key, value, false)))
                .collect();
            Value::Object(fields)
        }
        Value::Array(_) | Value::Object(_) => json!("[object]"),
        plain => plain.clone(),
    }
}

/// What an approval card shows about a call.
pub(super) fn display_args(args: &Value) -> String {
    const HIDDEN: &[&str] = &[
        "text",
        "value",
        "prompt_text",
        "headers",
        "authorization",
        "cookie",
        "password",
        "token",
        "secret",
    ];
    let mut shown = summarize(args);
    if let Some(shown) = shown.as_object_mut() {
        shown.retain(|key, _| !HIDDEN.contains(&key.to_lowercase().as_str()));
    }
    shown.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn entries_are_read_back_without_what_was_typed() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::default();
        let args = json!({ "ref": "e5", "text": "my secret words", "files": ["/a", "/b"] });
        log.record(
            dir.path(),
            Entry {
                tool: "computer_browser_type",
                thread_id: "t1",
                turn_id: Some("u1"),
                args: &args,
                effect: "refused",
                code: Some("approval_denied"),
            },
        );
        let raw = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
        assert!(!raw.contains("secret") && raw.contains(r#""text":{"chars":15}"#));
        assert_eq!(display_args(&args), r#"{"files":{"items":2},"ref":"e5"}"#);
        let page = crate::rpc::computer_audit::read(dir.path(), &json!({ "limit": 10 }))
            .await
            .unwrap();
        assert_eq!(page["entries"][0]["tool"], "computer_browser_type");
        assert_eq!(page["entries"][0]["code"], "approval_denied");
        assert_eq!(page["entries"][0]["turnId"], "u1");
    }

    #[test]
    fn a_full_log_keeps_its_newest_half() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let old: String = (0..MAX_ENTRIES)
            .map(|n| format!("{{\"n\":{n}}}\n"))
            .collect();
        // The last write before a crash can miss its line end.
        std::fs::write(&path, old + "{\"torn\":").unwrap();
        append(&path, "{\"new\":1}", &mut None).unwrap();
        let kept = std::fs::read_to_string(&path).unwrap();
        assert_eq!(kept.lines().count(), MAX_ENTRIES / 2);
        assert_eq!(kept.lines().last(), Some("{\"new\":1}"));
    }
}
