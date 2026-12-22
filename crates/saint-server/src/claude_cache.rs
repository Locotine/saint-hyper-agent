//! What is known about Claude's prompt cache (TypeScript `claudeCacheObservation.ts` and
//! `packages/shared/src/claudeCache.ts`): how long the conversation's prefix likely stays
//! cached, judged from the usage of its last request.

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

/// Claude Code asks before it resumes a conversation this large that rested this long.
const LARGE_CONTEXT_TOKENS: u64 = 100_000;
const REVIEW_IDLE_SECONDS: i64 = 70 * 60;

fn tokens(value: &Value) -> Option<u64> {
    let count = value.as_f64().filter(|n| n.is_finite() && *n >= 0.0)?;
    Some(count.round() as u64)
}

/// How long the prefix written by a request lives: `(longest, shortest)`.
fn lifetimes(usage: &Value) -> (Option<u64>, Option<u64>) {
    let written = &usage["cache_creation"];
    let some = |key: &str| tokens(&written[key]).is_some_and(|n| n > 0);
    let hour = some("ephemeral_1h_input_tokens").then_some(3_600);
    let minutes = some("ephemeral_5m_input_tokens").then_some(300);
    (hour.or(minutes), minutes.or(hour))
}

/// The observation saved with a conversation, if it is about that conversation.
pub(crate) fn restore(cursor: &Value) -> Option<Value> {
    let saved = &cursor["claudeCache"];
    let session = saved["nativeSessionId"].as_str()?;
    let resumed = cursor["resume"].as_str().or(cursor["sessionId"].as_str());
    let known = matches!(
        saved["state"].as_str(),
        Some("likely-warm" | "likely-expired" | "unknown")
    ) && saved["source"].is_string()
        && time(&saved["observedAt"]).is_some();
    (known && resumed == Some(session)).then(|| saved.clone())
}

/// One request of the main conversation.
pub(crate) struct Request<'a> {
    pub usage: &'a Value,
    pub message_id: &'a str,
    pub observed_at: &'a str,
    pub session_id: Option<&'a str>,
    pub model: Option<&'a str>,
}

/// What a request tells, given what was known before it.
pub(crate) fn after_request(request: &Request, previous: Option<&Value>) -> Value {
    let usage = request.usage;
    let previous = previous.filter(|previous| {
        previous["nativeSessionId"].as_str() == request.session_id
            && previous["model"].as_str() == request.model
    });
    // Later lines of a response repeat its id with updated usage.
    let same = previous.filter(|p| p["lastRequest"]["messageId"] == request.message_id);
    let input = tokens(&usage["input_tokens"]);
    let read = tokens(&usage["cache_read_input_tokens"]);
    let created = tokens(&usage["cache_creation_input_tokens"]);
    let (longest, shortest) = lifetimes(usage);
    // A read refreshes the lifetime of the prefix it read.
    let refreshed = same.is_some() || read.is_some_and(|n| n > 0) || longest.is_none();
    let kept = previous.filter(|_| refreshed);
    let kept_ttl = kept.and_then(|kept| kept["ttlSeconds"].as_u64());
    let kept_partial = kept_ttl.and(kept.and_then(|kept| kept["partialTtlSeconds"].as_u64()));
    let known = [longest, shortest, kept_ttl, kept_partial];
    let ttl = known.iter().flatten().max().copied();
    let partial = known.iter().flatten().min().copied();
    let context = [input, read, created, tokens(&usage["output_tokens"])];
    let context: Option<u64> = context.into_iter().sum();
    let cached = read.unwrap_or(0) + created.unwrap_or(0) > 0;

    let mut out = Map::new();
    let mut set = |key: &str, value: Value| {
        if !value.is_null() {
            out.insert(key.into(), value);
        }
    };
    set("nativeSessionId", json!(request.session_id));
    set("model", json!(request.model));
    set("observedAt", json!(request.observed_at));
    set("lastResponseAt", json!(request.observed_at));
    let reference = same.map(|same| same["cacheReferenceAt"].clone());
    let reference = reference.filter(|at| !at.is_null());
    set(
        "cacheReferenceAt",
        reference.unwrap_or_else(|| json!(request.observed_at)),
    );
    set("contextTokens", json!(context));
    if cached {
        set("ttlSeconds", json!(ttl));
        set(
            "partialTtlSeconds",
            json!(partial.filter(|_| partial != ttl)),
        );
    }
    set(
        "state",
        json!(if cached { "likely-warm" } else { "unknown" }),
    );
    set("source", json!("request-usage"));
    let mut last = json!({ "messageId": request.message_id });
    for (key, count) in [
        ("inputTokens", input),
        ("cacheReadInputTokens", read),
        ("cacheCreationInputTokens", created),
    ] {
        if let Some(count) = count {
            last[key] = json!(count);
        }
    }
    set("lastRequest", last);
    Value::Object(out)
}

/// Another model cannot use the prefix, however fresh it is.
pub(crate) fn for_model(mut observation: Value, model: Option<&str>) -> Value {
    let known = observation["model"].as_str();
    if model.is_some() && known.is_some() && model != known {
        if let Some(object) = observation.as_object_mut() {
            object.remove("estimatedCacheWriteUsd");
        }
        observation["state"] = json!("likely-expired");
        observation["source"] = json!("local-estimate");
    }
    observation
}

fn time(value: &Value) -> Option<DateTime<Utc>> {
    let at = DateTime::parse_from_rfc3339(value.as_str()?).ok()?;
    Some(at.with_timezone(&Utc))
}

/// What an observation is worth now: the state, and whether Claude Code would ask before it
/// resumes the conversation.
pub(crate) fn assess(observation: &Value, now: DateTime<Utc>) -> (&'static str, bool) {
    let unknown = ("unknown", false);
    let Some(observed_at) = time(&observation["observedAt"]) else {
        return unknown;
    };
    let responded_at = time(&observation["lastResponseAt"]);
    let refreshed_at = time(&observation["cacheReferenceAt"]).or(responded_at);
    let in_order = now >= observed_at
        && responded_at.map_or(true, |at| at <= observed_at)
        && refreshed_at.map_or(true, |at| at <= responded_at.unwrap_or(observed_at));
    if !in_order {
        return unknown;
    }
    let ttl = observation["ttlSeconds"].as_i64();
    let partial = observation["partialTtlSeconds"].as_i64();
    let age = refreshed_at.map(|at| (now - at).num_seconds());
    let state = match (observation["state"].as_str(), age, ttl) {
        (Some("likely-expired"), ..) => "likely-expired",
        (_, Some(age), Some(ttl)) if age >= ttl => "likely-expired",
        (_, Some(age), Some(_)) if partial.is_some_and(|partial| age >= partial) => "unknown",
        (_, Some(_), Some(_)) => "likely-warm",
        // Without a lifetime, a warm report says nothing about later.
        (Some("likely-warm"), ..) if now == observed_at => "likely-warm",
        _ => "unknown",
    };
    let rested = responded_at.is_some_and(|at| (now - at).num_seconds() >= REVIEW_IDLE_SECONDS);
    let large = tokens(&observation["contextTokens"]).is_some_and(|n| n >= LARGE_CONTEXT_TOKENS);
    (state, rested && large)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request<'a>(usage: &'a Value, message_id: &'a str, observed_at: &'a str) -> Request<'a> {
        Request {
            usage,
            message_id,
            observed_at,
            session_id: Some("s"),
            model: Some("m"),
        }
    }

    #[test]
    fn a_request_tells_how_long_its_prefix_lives() {
        let usage = json!({ "input_tokens": 1, "cache_read_input_tokens": 0, "output_tokens": 4,
            "cache_creation_input_tokens": 100_000, "cache_creation": {
                "ephemeral_1h_input_tokens": 90_000, "ephemeral_5m_input_tokens": 10_000 } });
        let first = after_request(&request(&usage, "a", "2026-01-01T00:00:00.000Z"), None);
        assert_eq!(
            first,
            json!({ "nativeSessionId": "s", "model": "m", "source": "request-usage",
                "observedAt": "2026-01-01T00:00:00.000Z",
                "lastResponseAt": "2026-01-01T00:00:00.000Z",
                "cacheReferenceAt": "2026-01-01T00:00:00.000Z", "state": "likely-warm",
                "contextTokens": 100_005, "ttlSeconds": 3600, "partialTtlSeconds": 300,
                "lastRequest": { "messageId": "a", "inputTokens": 1, "cacheReadInputTokens": 0,
                    "cacheCreationInputTokens": 100_000 } })
        );
        // The same response keeps the time its request was first seen.
        let later = after_request(&request(&usage, "a", "2026-01-01T00:01:00Z"), Some(&first));
        assert_eq!(later["cacheReferenceAt"], "2026-01-01T00:00:00.000Z");
        // A read keeps the lifetime of what it read.
        let read = json!({ "input_tokens": 1, "cache_read_input_tokens": 100_000,
            "cache_creation_input_tokens": 0, "output_tokens": 1 });
        let next = after_request(&request(&read, "b", "2026-01-01T00:02:00Z"), Some(&first));
        assert_eq!(next["ttlSeconds"], 3600);
        assert_eq!(next["cacheReferenceAt"], "2026-01-01T00:02:00Z");
        let uncached = after_request(&request(&json!({ "input_tokens": 1 }), "c", "x"), None);
        assert_eq!(uncached["state"], "unknown");
        assert!(uncached["contextTokens"].is_null());
    }

    #[test]
    fn an_observation_ages() {
        let seen = json!({ "observedAt": "2026-01-01T00:00:00Z", "state": "likely-warm",
            "lastResponseAt": "2026-01-01T00:00:00Z", "ttlSeconds": 3600,
            "partialTtlSeconds": 300, "contextTokens": 120_000, "model": "m" });
        let after = |observation: &Value, seconds: i64| {
            let start = time(&seen["observedAt"]).unwrap();
            assess(observation, start + chrono::Duration::seconds(seconds))
        };
        assert_eq!(after(&seen, 10), ("likely-warm", false));
        assert_eq!(after(&seen, 400), ("unknown", false));
        assert_eq!(after(&seen, 4_000), ("likely-expired", false));
        assert_eq!(after(&seen, 4_200), ("likely-expired", true));
        assert_eq!(after(&seen, -1), ("unknown", false));
        let other = for_model(seen.clone(), Some("n"));
        assert_eq!(after(&other, 10), ("likely-expired", false));
        assert_eq!(for_model(seen.clone(), Some("m")), seen);
    }

    #[test]
    fn a_saved_observation_belongs_to_its_conversation() {
        let saved = json!({ "nativeSessionId": "s", "observedAt": "2026-01-01T00:00:00Z",
            "state": "unknown", "source": "request-usage" });
        let of = |resume: &str| json!({ "resume": resume, "claudeCache": saved });
        assert_eq!(restore(&of("s")), Some(saved.clone()));
        assert_eq!(restore(&of("t")), None);
        assert_eq!(
            restore(&json!({ "resume": "s", "claudeCache": { "nativeSessionId": "s" } })),
            None
        );
    }
}
