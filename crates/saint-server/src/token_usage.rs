//! Provider usage updates as Saint's `ThreadTokenUsageSnapshot`, the payload of every
//! `context-window.updated` activity (TypeScript `normalizeCodexTokenUsage` in
//! `CodexAdapter.ts`, `tokenUsageSnapshotFromAcpUsageUpdate` in `AcpRuntimeModel.ts`, and
//! `buildContextWindowActivityPayload` in `providerRuntimeActivityProjection.ts`).
//!
//! The web context meter, context pressure, token stats, and flow accounting all read this
//! shape, not the provider's own.

use serde_json::{json, Map, Value};

/// A JSON number like JavaScript writes it: `70`, not `70.0`.
fn js_number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// The first finite number among `object[key]` for each key.
fn number(object: Option<&Map<String, Value>>, keys: &[&str]) -> Option<f64> {
    let object = object?;
    keys.iter()
        .find_map(|key| object.get(*key).and_then(Value::as_f64))
        .filter(|n| n.is_finite())
}

/// TypeScript `normalizeCodexTokenUsage`: Codex's `tokenUsage` (or the whole notification
/// params) as a snapshot. Codex compacts on its own, so pressure never fires for it.
pub(crate) fn normalize_codex_token_usage(value: &Value) -> Option<Value> {
    let usage = value.as_object()?;
    let pick = |a: &str, b: &str| {
        usage
            .get(a)
            .or_else(|| usage.get(b))
            .and_then(Value::as_object)
    };
    let total = pick("total_token_usage", "total");
    let last = pick("last_token_usage", "last");
    let total_processed = number(total, &["total_tokens", "totalTokens"]);
    let used = number(last, &["total_tokens", "totalTokens"]).or(total_processed)?;
    if used <= 0.0 {
        return None;
    }
    let max = number(Some(usage), &["model_context_window", "modelContextWindow"]);
    let input = number(last, &["input_tokens", "inputTokens"]);
    let cached = number(last, &["cached_input_tokens", "cachedInputTokens"]);
    let output = number(last, &["output_tokens", "outputTokens"]);
    let reasoning = number(last, &["reasoning_output_tokens", "reasoningOutputTokens"]);
    let total_input = number(total, &["input_tokens", "inputTokens"]);
    let total_output = number(total, &["output_tokens", "outputTokens"]);
    let total_cached = number(total, &["cached_input_tokens", "cachedInputTokens"]);
    let total_writes = number(
        total,
        &["cacheWriteInputTokens", "cache_write_input_tokens"],
    );

    let mut snapshot = Map::new();
    snapshot.insert("usedTokens".into(), js_number(used));
    if let (Some(input), Some(output)) = (total_input, total_output) {
        let mut cumulative = Map::new();
        cumulative.insert("inputTokens".into(), js_number(input));
        cumulative.insert("outputTokens".into(), js_number(output));
        if let Some(cached) = total_cached {
            cumulative.insert("cachedInputTokens".into(), js_number(cached));
        }
        if let Some(writes) = total_writes {
            cumulative.insert("cacheCreationInputTokens".into(), js_number(writes));
        }
        snapshot.insert("cumulativeUsage".into(), Value::Object(cumulative));
    }
    if let Some(total) = total_processed.filter(|total| *total > used) {
        snapshot.insert("totalProcessedTokens".into(), js_number(total));
    }
    let optional = [
        ("maxTokens", max),
        ("inputTokens", input),
        ("cachedInputTokens", cached),
        ("outputTokens", output),
        ("reasoningOutputTokens", reasoning),
        ("lastUsedTokens", Some(used)),
        ("lastInputTokens", input),
        ("lastCachedInputTokens", cached),
        ("lastOutputTokens", output),
        ("lastReasoningOutputTokens", reasoning),
    ];
    for (key, value) in optional {
        if let Some(value) = value {
            snapshot.insert(key.into(), js_number(value));
        }
    }
    snapshot.insert("compactsAutomatically".into(), json!(true));
    Some(Value::Object(snapshot))
}

/// TypeScript `tokenUsageSnapshotFromAcpUsageUpdate`: an ACP `usage_update` (`used` of `size`).
pub(crate) fn acp_usage_snapshot(update: &Value) -> Option<Value> {
    let used = update["used"].as_u64()?;
    let max = update["size"].as_u64().filter(|size| *size > 0);
    let mut snapshot = json!({ "usedTokens": used });
    if let Some(max) = max {
        let percent = (used as f64 / max as f64 * 100.0).clamp(0.0, 100.0);
        snapshot["usedPercent"] = js_number(percent);
        snapshot["maxTokens"] = json!(max);
    }
    snapshot["compactsAutomatically"] = json!(true);
    Some(snapshot)
}

/// TypeScript `normalizeOpenCodeTokenUsage`: the tokens of one OpenCode message.
pub(crate) fn opencode_usage_snapshot(tokens: &Value, max: Option<u64>) -> Option<Value> {
    let input = tokens["input"].as_u64()?;
    let output = tokens["output"].as_u64()?;
    let reasoning = tokens["reasoning"].as_u64()?;
    let cached = tokens["cache"]["read"].as_u64()? + tokens["cache"]["write"].as_u64()?;
    let total = input + cached + output + reasoning;
    if total == 0 {
        return None;
    }
    let used = max.map_or(total, |max| total.min(max));
    let mut snapshot = json!({
        "usedTokens": used,
        "totalProcessedTokens": total,
        "inputTokens": input,
        "cachedInputTokens": cached,
        "outputTokens": output,
        "reasoningOutputTokens": reasoning,
        "lastUsedTokens": used,
        "lastInputTokens": input,
        "lastCachedInputTokens": cached,
        "lastOutputTokens": output,
        "lastReasoningOutputTokens": reasoning,
    });
    if let Some(max) = max {
        snapshot["maxTokens"] = json!(max);
    }
    Some(snapshot)
}

/// How many tokens a Codex turn processed. Codex reports the total of the whole conversation, and
/// repeats the last report of an earlier turn when a conversation is resumed.
#[derive(Default)]
pub(crate) struct CodexTurnTokens {
    turn: Option<String>,
    before: f64,
}

impl CodexTurnTokens {
    /// Adds the turn's count to the snapshot made of `params`.
    pub fn count(&mut self, params: &Value, snapshot: &mut Value) {
        let sum = |usage: &Value| {
            Some(usage["inputTokens"].as_f64()? + usage["outputTokens"].as_f64()?)
        };
        let Some(total) = sum(&snapshot["cumulativeUsage"]) else {
            return;
        };
        let turn = params["turnId"].as_str().unwrap_or_default();
        if self.turn.as_deref() != Some(turn) {
            self.turn = Some(turn.to_owned());
            self.before = total - snapshot["lastUsedTokens"].as_f64().unwrap_or(0.0);
        }
        snapshot["turnTokens"] = js_number((total - self.before).max(0.0));
    }
}

/// The `context-window.updated` payload of a Codex `thread/tokenUsage/updated`: TypeScript
/// records Saint's snapshot shape, not Codex's.
pub(crate) fn codex_context_window(params: &Value, session: Option<&str>) -> Option<Value> {
    let usage = params.get("tokenUsage").filter(|usage| usage.is_object());
    let usage = normalize_codex_token_usage(usage.unwrap_or(params))?;
    context_window_payload(
        usage,
        "codex",
        session.or_else(|| params["threadId"].as_str()),
    )
}

/// TypeScript `buildContextWindowActivityPayload`: the snapshot stamped with the provider that
/// processed it and its usage session, or `None` when it says nothing.
pub(crate) fn context_window_payload(
    mut usage: Value,
    provider: &str,
    usage_session_id: Option<&str>,
) -> Option<Value> {
    let positive = |key: &str| {
        usage[key]
            .as_f64()
            .is_some_and(|n| n.is_finite() && n > 0.0)
    };
    let finite = |key: &str| usage[key].as_f64().is_some_and(f64::is_finite);
    let says_something = positive("usedTokens")
        || finite("usedPercent")
        || finite("maxTokens")
        || positive("totalProcessedTokens");
    if !says_something {
        return None;
    }
    let object = usage.as_object_mut()?;
    object.insert("provider".into(), json!(provider));
    if let Some(id) = usage_session_id.filter(|id| !id.is_empty()) {
        object.insert("usageSessionId".into(), json!(id));
    }
    Some(usage)
}

/// TypeScript `claudePromptTokensFromRawUsage`.
fn claude_prompt_tokens(usage: &Value) -> f64 {
    [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ]
    .iter()
    .filter_map(|key| usage[*key].as_f64().filter(|n| n.is_finite()))
    .sum()
}

/// TypeScript `normalizeClaudeTokenUsage`: one Claude API call's `usage` as a snapshot,
/// capped at the context window when it is known.
pub(crate) fn normalize_claude_token_usage(
    usage: &Value,
    context_window: Option<f64>,
) -> Option<Value> {
    if !usage.is_object() {
        return None;
    }
    let input = claude_prompt_tokens(usage);
    let output = usage["output_tokens"]
        .as_f64()
        .filter(|n| n.is_finite())
        .unwrap_or(0.0);
    let derived = input + output;
    let total = usage["total_tokens"]
        .as_f64()
        .filter(|n| n.is_finite())
        .or((derived > 0.0).then_some(derived))
        .filter(|total| *total > 0.0)?;
    let max = context_window.filter(|max| max.is_finite() && *max > 0.0);
    let used = max.map_or(total, |max| total.min(max));
    let mut snapshot = Map::new();
    snapshot.insert("usedTokens".into(), js_number(used));
    snapshot.insert("lastUsedTokens".into(), js_number(used));
    if total > used {
        snapshot.insert("totalProcessedTokens".into(), js_number(total));
    }
    if input > 0.0 {
        snapshot.insert("inputTokens".into(), js_number(input));
    }
    if output > 0.0 {
        snapshot.insert("outputTokens".into(), js_number(output));
    }
    if let Some(max) = max {
        snapshot.insert("maxTokens".into(), js_number(max));
    }
    for (raw, key) in [("tool_uses", "toolUses"), ("duration_ms", "durationMs")] {
        if let Some(n) = usage[raw].as_f64().filter(|n| n.is_finite()) {
            snapshot.insert(key.into(), js_number(n));
        }
    }
    Some(Value::Object(snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_usage_normalizes_like_typescript() {
        let params = json!({
            "threadId": "th",
            "tokenUsage": {
                "total": { "totalTokens": 30000, "inputTokens": 25000, "outputTokens": 5000, "cachedInputTokens": 20000 },
                "last": { "totalTokens": 15000, "inputTokens": 14000, "outputTokens": 1000, "cachedInputTokens": 12000, "reasoningOutputTokens": 300 },
                "modelContextWindow": 272000,
            },
        });
        let snapshot = normalize_codex_token_usage(&params["tokenUsage"]).unwrap();
        assert_eq!(
            snapshot,
            json!({
                "usedTokens": 15000,
                "cumulativeUsage": { "inputTokens": 25000, "outputTokens": 5000, "cachedInputTokens": 20000 },
                "totalProcessedTokens": 30000,
                "maxTokens": 272000,
                "inputTokens": 14000,
                "cachedInputTokens": 12000,
                "outputTokens": 1000,
                "reasoningOutputTokens": 300,
                "lastUsedTokens": 15000,
                "lastInputTokens": 14000,
                "lastCachedInputTokens": 12000,
                "lastOutputTokens": 1000,
                "lastReasoningOutputTokens": 300,
                "compactsAutomatically": true,
            })
        );
        assert_eq!(
            normalize_codex_token_usage(&json!({"last": {"totalTokens": 0}})),
            None
        );
        let payload = context_window_payload(snapshot, "codex", Some("th")).unwrap();
        assert_eq!(
            (
                payload["provider"].clone(),
                payload["usageSessionId"].clone()
            ),
            (json!("codex"), json!("th"))
        );
    }

    #[test]
    fn a_codex_turn_counts_its_own_tokens() {
        let mut tokens = CodexTurnTokens::default();
        let mut after = |turn: &str, total: u64, last: u64| {
            let usage = |n: u64| json!({ "totalTokens": n, "inputTokens": n - 1, "outputTokens": 1 });
            let params = json!({ "threadId": "th", "turnId": turn,
                "tokenUsage": { "total": usage(total), "last": usage(last) } });
            let mut snapshot = codex_context_window(&params, None).unwrap();
            tokens.count(&params, &mut snapshot);
            snapshot["turnTokens"].as_u64().unwrap()
        };
        // The report of the turn before, repeated when the conversation is resumed.
        after("old", 90_000, 20_000);
        assert_eq!(after("new", 111_000, 21_000), 21_000);
        assert_eq!(after("new", 133_000, 22_000), 43_000);
    }

    #[test]
    fn claude_usage_normalizes_like_typescript() {
        let usage = json!({"input_tokens": 10, "cache_creation_input_tokens": 500, "cache_read_input_tokens": 18000, "output_tokens": 40});
        assert_eq!(
            normalize_claude_token_usage(&usage, Some(200_000.0)),
            Some(
                json!({"usedTokens": 18550, "lastUsedTokens": 18550, "inputTokens": 18510, "outputTokens": 40, "maxTokens": 200000})
            )
        );
        assert_eq!(
            normalize_claude_token_usage(&usage, Some(1000.0)).unwrap()["totalProcessedTokens"],
            18550
        );
        assert_eq!(
            normalize_claude_token_usage(&json!({"input_tokens": 0}), None),
            None
        );
    }

    #[test]
    fn acp_usage_normalizes_like_typescript() {
        assert_eq!(
            acp_usage_snapshot(&json!({"sessionUpdate": "usage_update", "used": 50, "size": 200})),
            Some(
                json!({"usedTokens": 50, "usedPercent": 25, "maxTokens": 200, "compactsAutomatically": true})
            )
        );
        assert_eq!(
            acp_usage_snapshot(&json!({"used": 0})),
            Some(json!({"usedTokens": 0, "compactsAutomatically": true}))
        );
        assert_eq!(acp_usage_snapshot(&json!({"used": -1})), None);
        // An empty snapshot is not recorded.
        assert_eq!(
            context_window_payload(
                json!({"usedTokens": 0, "compactsAutomatically": true}),
                "antigravity",
                None
            ),
            None
        );
    }
}
