//! Keeps `saint_api_execute` results small (TypeScript `outputGuard.ts`): up to 8 KiB is
//! returned as is; more is stored in the Ledger and answered with clipped strings or, when
//! that is still too large, a shape summary and a preview.

use serde_json::{json, Map, Value};

const MAX_INLINE_BYTES: usize = 8_192;
const PREVIEW_CHARS: usize = 1_800;
const COMPACT_TRIGGER_CHARS: usize = 240;
const COMPACT_HEAD_CHARS: usize = 120;
const COMPACT_TAIL_CHARS: usize = 60;

/// The first `max` characters, with `…` when something was cut.
pub(super) fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// Middle-clips long strings, counting them; ids, keys, and numbers stay whole.
fn compact_strings(value: &Value, clipped: &mut usize) -> Value {
    match value {
        Value::String(text) => {
            let chars = text.chars().count();
            if chars <= COMPACT_TRIGGER_CHARS {
                return value.clone();
            }
            *clipped += 1;
            let head: String = text.chars().take(COMPACT_HEAD_CHARS).collect();
            let tail: String = text.chars().skip(chars - COMPACT_TAIL_CHARS).collect();
            let omitted = chars - COMPACT_HEAD_CHARS - COMPACT_TAIL_CHARS;
            json!(format!("{head}…[+{omitted}c]…{tail}"))
        }
        Value::Array(items) => items.iter().map(|v| compact_strings(v, clipped)).collect(),
        Value::Object(map) => map
            .iter()
            .map(|(key, v)| (key.clone(), compact_strings(v, clipped)))
            .collect::<Map<_, _>>()
            .into(),
        _ => value.clone(),
    }
}

/// JavaScript `typeof`, with `null` named.
fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) | Value::Object(_) => "object",
    }
}

fn joined_keys(map: &Map<String, Value>, max: usize) -> String {
    let keys: Vec<&str> = map.keys().take(max).map(String::as_str).collect();
    let more = if map.len() > max { ", ..." } else { "" };
    format!("{{ {}{more} }}", keys.join(", "))
}

fn summarize_shape(value: &Value) -> String {
    match value {
        Value::Array(items) => match items.first() {
            None => "Array(0)".to_string(),
            Some(Value::Object(map)) => {
                format!("Array({}) of {}", items.len(), joined_keys(map, 10))
            }
            Some(sample) => format!("Array({}) of {}", items.len(), type_name(sample)),
        },
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .take(10)
                .map(|(key, child)| match child {
                    Value::Array(items) => {
                        let element = match items.first() {
                            None => String::new(),
                            Some(Value::Object(map)) => format!("<{}>", joined_keys(map, 8)),
                            Some(sample) => format!("<{}>", type_name(sample)),
                        };
                        format!("{key}: Array({}){element}", items.len())
                    }
                    Value::Object(map) => format!("{key}: {}", joined_keys(map, 6)),
                    _ => format!("{key}: {}", type_name(child)),
                })
                .collect();
            let more = if map.len() > 10 { ", ..." } else { "" };
            format!("{{ {}{more} }}", parts.join(", "))
        }
        _ => type_name(value).to_string(),
    }
}

/// The fields that carry `value` in the tool's answer. `store` keeps the full JSON in the
/// Ledger and returns its handle, or `None` when it could not.
pub(super) fn guard(value: Value, store: impl FnOnce(&str) -> Option<String>) -> Value {
    let total_bytes = value.to_string().len();
    if total_bytes <= MAX_INLINE_BYTES {
        return json!({ "result": value });
    }
    let pretty = serde_json::to_string_pretty(&value).unwrap_or_default();
    let total_lines = pretty.split('\n').count();
    let handle = store(&pretty);

    let mut clipped = 0;
    let compacted = compact_strings(&value, &mut clipped);
    let mut out = if clipped > 0 && compacted.to_string().len() <= MAX_INLINE_BYTES {
        let hint = match &handle {
            Some(handle) => format!("Strings >{COMPACT_TRIGGER_CHARS} chars were middle-clipped to fit inline (full lossless JSON stored in {handle}). Never guess omitted text; if you need the full text of a clipped field, project that specific field in saint_api_execute."),
            None => format!("Strings >{COMPACT_TRIGGER_CHARS} chars were middle-clipped to fit inline. Never guess omitted text; project the specific field in saint_api_execute if full text is needed."),
        };
        json!({
            "result": compacted,
            "compactedStrings": true,
            "originalBytes": total_bytes,
            "hint": hint,
        })
    } else {
        let hint = match &handle {
            Some(handle) => format!("Result exceeded {MAX_INLINE_BYTES} bytes and was stored in Ledger ({handle}, {total_lines} lines). Prefer one filtered saint_api_execute call that projects only the needed fields (see shape above) instead of paging this handle repeatedly with saint_get."),
            None => format!("Result exceeded {MAX_INLINE_BYTES} bytes. Project/filter only the needed fields inside saint_api_execute before returning."),
        };
        json!({
            "truncated": true,
            "totalBytes": total_bytes,
            "totalLines": total_lines,
            "shape": summarize_shape(&value),
            "preview": clip(&pretty, PREVIEW_CHARS),
            "hint": hint,
        })
    };
    if let Some(handle) = handle {
        out["ledgerHandle"] = json!(handle);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_results_are_compacted_then_summarized() {
        let long = format!("START_{}_END", "a".repeat(2_000));
        let small = guard(json!({ "trace": long }), |_| unreachable!());
        assert_eq!(small, json!({ "result": { "trace": long } }));

        let rows: Vec<Value> = (0..18)
            .map(|i| json!({ "id": i, "trace": format!("HEAD_{i} {} TAIL_{i}", "é".repeat(420)) }))
            .collect();
        let compacted = guard(json!({ "rows": rows }), |full| {
            assert!(full.contains("TAIL_17"));
            Some("code:abc".to_string())
        });
        assert_eq!(compacted["compactedStrings"], true);
        assert_eq!(compacted["ledgerHandle"], "code:abc");
        let trace = compacted["result"]["rows"][17]["trace"].as_str().unwrap();
        assert!(trace.starts_with("HEAD_17") && trace.ends_with("TAIL_17"));

        let rows: Vec<Value> = (0..900)
            .map(|i| json!({ "index": i, "ok": true }))
            .collect();
        let summary = guard(json!({ "rows": rows, "next": null }), |_| None);
        assert_eq!(summary["truncated"], true);
        assert_eq!(
            summary["shape"],
            "{ next: null, rows: Array(900)<{ index, ok }> }"
        );
        assert!(summary["preview"].as_str().unwrap().ends_with('…'));
        assert!(summary.get("ledgerHandle").is_none());
    }
}
