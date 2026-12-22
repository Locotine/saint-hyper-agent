//! Input schemas of the external integration tools (contracts `externalMcp.ts`), failing with
//! the `SchemaError(...)` text TypeScript's decoder returns.

use serde_json::{json, Map, Value};

use super::creation_input::{bool_field, excess_key, literal_field, text_field, Path};
use super::inline_visual_spec::shown;
use crate::provider_instances::PROVIDER_KINDS;

pub(super) const MAX_PROMPT_CHARS: usize = 100_000;
const MAX_REQUEST_ID_CHARS: usize = 256;
const MAX_TITLE_CHARS: usize = 240;
const MAX_MESSAGE_CHARS: u64 = 10_000;
pub(super) const MAX_WAIT_MS: u64 = 60_000;

/// Reads the fields of one tool call into `out`, in schema order.
struct Fields<'a> {
    map: &'a Map<String, Value>,
    path: Path,
    out: Value,
}

impl Fields<'_> {
    fn text(&mut self, key: &str, required: bool, max: Option<usize>) -> Result<(), String> {
        if let Some(text) = text_field(self.map, key, &self.path, required, true, 1, max)? {
            self.out[key] = json!(text);
        }
        Ok(())
    }

    fn literal(&mut self, key: &str, required: bool, allowed: &[&str]) -> Result<(), String> {
        if required && !self.map.contains_key(key) {
            return Err(self.path.key(key).issue("Missing key"));
        }
        if let Some(text) = literal_field(self.map, key, allowed, &self.path)? {
            self.out[key] = json!(text);
        }
        Ok(())
    }

    fn integer(&mut self, key: &str, min: u64, max: Option<u64>) -> Result<(), String> {
        let Some(value) = self.map.get(key) else {
            return Ok(());
        };
        let issue = |expected: String| {
            Err(self
                .path
                .key(key)
                .issue(format!("Expected {expected}, got {}", shown(value))))
        };
        let Some(number) = value.as_f64() else {
            return issue("number | undefined".to_string());
        };
        if number.fract() != 0.0 {
            return issue("an integer".to_string());
        }
        if number < min as f64 {
            return issue(format!("a value greater than or equal to {min}"));
        }
        if let Some(max) = max.filter(|max| number > *max as f64) {
            return issue(format!("a value less than or equal to {max}"));
        }
        self.out[key] = json!(number as u64);
        Ok(())
    }
}

fn decode(
    args: &Value,
    allowed: &[&str],
    read: impl FnOnce(&mut Fields<'_>) -> Result<(), String>,
) -> Result<Value, String> {
    let empty = Map::new();
    let mut fields = Fields {
        map: args.as_object().unwrap_or(&empty),
        path: Path::default(),
        out: json!({}),
    };
    excess_key(fields.map, allowed, &fields.path)
        .and_then(|()| read(&mut fields))
        .map_err(|issue| format!("SchemaError({issue})"))?;
    Ok(fields.out)
}

/// `ExternalMcpCreateTaskInput`.
pub(super) fn create_task(args: &Value) -> Result<Value, String> {
    let keys = [
        "requestId",
        "projectId",
        "provider",
        "instanceId",
        "model",
        "options",
        "prompt",
        "title",
        "environment",
        "runtimeMode",
        "baseRef",
        "enableComputerControl",
    ];
    decode(args, &keys, |f| {
        f.text("requestId", true, Some(MAX_REQUEST_ID_CHARS))?;
        f.text("projectId", true, None)?;
        f.literal("provider", true, &PROVIDER_KINDS)?;
        f.text("instanceId", false, None)?;
        f.text("model", true, None)?;
        match f.map.get("options") {
            None => {}
            Some(options @ Value::Object(_)) => f.out["options"] = options.clone(),
            Some(other) => {
                return Err(f
                    .path
                    .key("options")
                    .issue(format!("Expected object | undefined, got {}", shown(other))))
            }
        }
        f.text("prompt", true, Some(MAX_PROMPT_CHARS))?;
        f.text("title", false, Some(MAX_TITLE_CHARS))?;
        f.literal("environment", false, &["local", "worktree"])?;
        f.literal(
            "runtimeMode",
            false,
            &["approval-required", "auto", "full-access"],
        )?;
        f.text("baseRef", false, None)?;
        if let Some(on) = bool_field(f.map, "enableComputerControl", &f.path)? {
            f.out["enableComputerControl"] = json!(on);
        }
        Ok(())
    })
}

/// `ExternalMcpSendMessageInput`.
pub(super) fn send_message(args: &Value) -> Result<Value, String> {
    decode(args, &["threadId", "message", "requestId"], |f| {
        f.text("threadId", true, None)?;
        f.text("message", true, Some(MAX_PROMPT_CHARS))?;
        f.text("requestId", false, Some(MAX_REQUEST_ID_CHARS))
    })
}

/// `ExternalMcpReadTaskInput`.
pub(super) fn read_task(args: &Value) -> Result<Value, String> {
    let keys = [
        "threadId",
        "cursor",
        "messageLimit",
        "maxMessageChars",
        "messageIndex",
        "messageOffsetChars",
        "messageId",
        "messageVersion",
    ];
    decode(args, &keys, |f| {
        f.text("threadId", true, None)?;
        if let Some(cursor) = text_field(f.map, "cursor", &f.path, false, false, 0, None)? {
            f.out["cursor"] = json!(cursor);
        }
        f.integer("messageLimit", 1, Some(100))?;
        f.integer("maxMessageChars", 50, Some(MAX_MESSAGE_CHARS))?;
        f.integer("messageIndex", 0, None)?;
        f.integer("messageOffsetChars", 0, None)?;
        f.text("messageId", false, None)?;
        f.text("messageVersion", false, None)
    })
}

/// `ExternalMcpWaitTaskInput`. `runId` stays present as `null` when it was sent that way.
pub(super) fn wait_task(args: &Value) -> Result<Value, String> {
    decode(args, &["threadId", "runId", "timeoutMs"], |f| {
        f.text("threadId", true, None)?;
        if f.map.get("runId") == Some(&Value::Null) {
            f.out["runId"] = Value::Null;
        } else {
            f.text("runId", false, None)?;
        }
        f.integer("timeoutMs", 0, Some(MAX_WAIT_MS))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_are_trimmed_and_checked() {
        let task = json!({
            "requestId": " r ", "projectId": "p", "provider": "codex", "model": "m",
            "prompt": "do it", "runtimeMode": "auto",
        });
        let decoded = create_task(&task).unwrap();
        assert_eq!(decoded["requestId"], "r");
        assert_eq!(decoded["runtimeMode"], "auto");
        let mut wrong = task.clone();
        wrong["provider"] = json!("cursor");
        assert!(create_task(&wrong)
            .unwrap_err()
            .starts_with("SchemaError(Expected \"codex\""));
        wrong = task;
        wrong["branch"] = json!("x");
        assert!(create_task(&wrong).unwrap_err().contains("Unexpected key"));
        assert_eq!(
            wait_task(&json!({ "threadId": "t", "timeoutMs": 60_001 })).unwrap_err(),
            "SchemaError(Expected a value less than or equal to 60000, got 60001\n  at [\"timeoutMs\"])"
        );
        let pinned = wait_task(&json!({ "threadId": "t", "runId": null })).unwrap();
        assert!(pinned.as_object().unwrap().contains_key("runId"));
        assert_eq!(
            send_message(&json!({ "threadId": "t" })).unwrap_err(),
            "SchemaError(Missing key\n  at [\"message\"])"
        );
        assert!(read_task(&json!({ "threadId": "t", "messageLimit": 0 })).is_err());
    }
}
