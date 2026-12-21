//! Thread diagnostic page readers (TypeScript `agentGateway/threadDiagnosticTools.ts` and
//! `diagnosticCursor.ts`): stable, bounded pages of projected activity, the durable event
//! journal and retained provider-runtime events. The owner's `server.readThreadDiagnostics`
//! uses the same readers, as in TypeScript `ownerThreadDiagnostics.ts`.

use std::sync::Arc;

use base64::Engine as _;
use saint_sqlite::repo_features::DiagnosticPageQuery;
use serde_json::{json, Value};

use super::automation_tools::{db_read, require_thread_shell};
use super::tool_input::{read_bool, read_number, read_string, required_string};
use super::{load_tools, GatewayCaller, GatewayTool, ToolFailure, ToolGroup};
use crate::thread_diagnostics::{
    group_events, sanitize_diagnostic_value, shape_events, shape_runtime_events,
};
use crate::AppState;

type ToolResult = Result<Value, ToolFailure>;

const DEFAULT_PAGE_LIMIT: f64 = 50.0;
const MAX_PAGE_LIMIT: f64 = 200.0;
const DETAILED_ACTIVITY_LIMIT: usize = 50;
const DETAILED_EVENT_LIMIT: usize = 25;
const EVENT_SCAN_CHUNK_SIZE: usize = 250;
const EVENT_MAX_COALESCING_SCAN: usize = 10_000;
/// TypeScript `RUNTIME_RECONCILIATION_MAX_TURN_AGE_MS`.
const RUNTIME_RECONCILIATION_MAX_TURN_AGE_MS: i64 = 45 * 60_000;
/// TypeScript `PROVIDER_RUNTIME_EVENT_RETAIN_ACCEPTED`.
pub(crate) const RUNTIME_EVENT_RETAIN_ACCEPTED: i64 = 512;

pub(super) fn tools() -> Vec<GatewayTool> {
    load_tools(
        include_str!("diagnostic_tools.json"),
        ToolGroup::Diagnostics,
    )
}

pub(super) async fn call(
    state: &Arc<AppState>,
    _caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> ToolResult {
    match name {
        "saint_read_thread_activity" => read_activity(state, args),
        "saint_read_thread_events" => read_events(state, args),
        "saint_read_thread_runtime_events" => read_runtime_events(state, args),
        "saint_diagnose_thread" => diagnose_thread(state, args),
        other => Err(format!("Unknown Saint tool \"{other}\".").into()),
    }
}

/// The owner's `server.readThreadDiagnostics` (TypeScript `makeOwnerThreadDiagnosticReader`):
/// the same readers, refusing options of the other source. Every failure is reported without
/// its text, which may carry paths or provider output.
pub(crate) fn read_owner_page(state: &AppState, request: &Value) -> Result<Value, String> {
    const REFUSED: &str = "Thread diagnostic request was refused.";
    let source = request["source"].as_str();
    let has = |key: &str| !request[key].is_null();
    if (source == Some("events") && (has("turnId") || has("includeDetails")))
        || (source == Some("runtime") && has("payloadMode"))
    {
        return Err("Diagnostic options do not match the requested source.".into());
    }
    let mut args = request.clone();
    if let Some(object) = args.as_object_mut() {
        object.remove("source");
    }
    match source {
        Some("events") => read_events(state, &args),
        Some("runtime") => read_runtime_events(state, &args),
        _ => return Err(REFUSED.into()),
    }
    .map_err(|_| REFUSED.to_string())
}

/// TypeScript `readStringArrayArg`.
fn read_string_array(args: &Value, name: &str) -> Result<Vec<String>, ToolFailure> {
    match &args[name] {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| {
                format!("Argument \"{name}\" must be an array of non-empty strings.").into()
            }),
        _ => Err(format!("Argument \"{name}\" must be an array of non-empty strings.").into()),
    }
}

/// TypeScript `readDiagnosticPageLimit`.
fn read_page_limit(args: &Value) -> Result<usize, ToolFailure> {
    let limit = read_number(args, "limit")?.unwrap_or(DEFAULT_PAGE_LIMIT);
    Ok(limit.floor().clamp(1.0, MAX_PAGE_LIMIT) as usize)
}

/// A JavaScript string sort key: UTF-16 code units.
fn js_order(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// One filter value of a cursor's fingerprint.
enum Filter<'a> {
    Text(Option<&'a str>),
    List(&'a [String]),
}

/// TypeScript `diagnosticFilterFingerprint`: filters sorted by name, list values deduplicated
/// and sorted, as JSON.
fn filter_fingerprint(filters: &[(&str, Filter<'_>)]) -> String {
    let mut entries: Vec<(&str, Value)> = filters
        .iter()
        .map(|(key, filter)| {
            let value = match filter {
                Filter::Text(text) => json!(text),
                Filter::List(values) => {
                    let mut unique: Vec<&String> = Vec::new();
                    for value in values.iter() {
                        if !unique.contains(&value) {
                            unique.push(value);
                        }
                    }
                    unique.sort_by_key(|v| js_order(v));
                    json!(unique)
                }
            };
            (*key, value)
        })
        .collect();
    entries.sort_by_key(|(key, _)| js_order(key));
    let pairs: Vec<Value> = entries.into_iter().map(|(k, v)| json!([k, v])).collect();
    Value::Array(pairs).to_string()
}

/// A decoded page cursor: the high-water mark the first page pinned, and where to continue.
struct Cursor {
    high_water: i64,
    before: i64,
}

/// TypeScript `encodeDiagnosticCursor`: base64url JSON in TypeScript's key order.
fn encode_cursor(kind: &str, thread_id: &str, fingerprint: &str, high: i64, before: i64) -> String {
    let text = format!(
        "{{\"version\":1,\"kind\":{},\"threadId\":{},\"filterFingerprint\":{},\"highWaterSequence\":{high},\"beforeSequence\":{before}}}",
        json!(kind),
        json!(thread_id),
        json!(fingerprint),
    );
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text)
}

/// TypeScript `decodeDiagnosticCursor`: a cursor only continues the page it came from.
fn decode_cursor(
    raw: Option<&str>,
    kind: &str,
    thread_id: &str,
    fingerprint: &str,
) -> Result<Option<Cursor>, ToolFailure> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    const MAX_SAFE: i64 = (1 << 53) - 1;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw.trim_end_matches('='))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let safe = |value: &Value| {
        value
            .as_i64()
            .filter(|n| (0..=MAX_SAFE).contains(n))
            .or_else(|| {
                value
                    .as_f64()
                    .filter(|f| f.fract() == 0.0 && (0.0..=MAX_SAFE as f64).contains(f))
                    .map(|f| f as i64)
            })
    };
    let cursor = decoded.and_then(|value| {
        let valid = value["version"] == 1
            && value["kind"] == kind
            && value["threadId"] == thread_id
            && value["filterFingerprint"] == fingerprint;
        let high = safe(&value["highWaterSequence"])?;
        let before = safe(&value["beforeSequence"])?;
        (valid && before <= high).then_some(Cursor {
            high_water: high,
            before,
        })
    });
    cursor.map(Some).ok_or_else(|| {
        format!("Argument \"cursor\" is not a valid {kind} cursor for thread \"{thread_id}\".")
            .into()
    })
}

/// `requestedLimit`/`appliedLimit` when detail capped the page, as TypeScript reports them.
fn note_limits(result: &mut Value, requested: usize, applied: usize) {
    if requested != applied {
        result["requestedLimit"] = json!(requested);
        result["appliedLimit"] = json!(applied);
    }
}

/// TypeScript `saint_read_thread_activity`.
fn read_activity(state: &AppState, args: &Value) -> ToolResult {
    let thread_id = required_string(args, "threadId")?;
    require_thread_shell(state, &thread_id)?;
    let turn_id = read_string(args, "turnId", false)?;
    let kinds = read_string_array(args, "kinds")?;
    let fingerprint = filter_fingerprint(&[
        ("turnId", Filter::Text(turn_id.as_deref())),
        ("kinds", Filter::List(&kinds)),
    ]);
    let cursor_arg = read_string(args, "cursor", false)?;
    let cursor = decode_cursor(cursor_arg.as_deref(), "activity", &thread_id, &fingerprint)?;
    let requested = read_page_limit(args)?;
    let include_details = read_bool(args, "includeDetails")?.unwrap_or(false);
    let limit = if include_details {
        requested.min(DETAILED_ACTIVITY_LIMIT)
    } else {
        requested
    };
    let (coverage_high, unsequenced) = db_read(state, |db| db.activity_coverage(&thread_id))?;
    let high_water = cursor.as_ref().map_or(coverage_high, |c| c.high_water);
    let rows = db_read(state, |db| {
        db.read_activities_page(&DiagnosticPageQuery {
            thread_id: &thread_id,
            through_inclusive: high_water,
            before_exclusive: cursor.as_ref().map(|c| c.before),
            limit: limit + 1,
            turn_id: turn_id.as_deref(),
            types: &kinds,
        })
    })?;
    let has_older = rows.len() > limit;
    let page = &rows[..rows.len().min(limit)];
    let activities: Vec<Value> = page
        .iter()
        .rev()
        .map(|row| {
            let mut activity = json!({
                "sequence": row["sequence"],
                "activityId": row["activityId"],
                "turnId": row["turnId"],
                "tone": row["tone"],
                "kind": row["kind"],
                "summary": row["summary"],
                "createdAt": row["createdAt"],
            });
            if include_details {
                activity["detail"] = sanitize_diagnostic_value(&row["payload"]);
            }
            activity
        })
        .collect();
    let mut result = json!({
        "threadId": thread_id,
        "activities": activities,
        "coverage": {
            "source": "projection_thread_activities",
            "highWaterSequence": high_water,
            "sourceComplete": unsequenced == 0,
            "unsequencedCount": unsequenced,
            "pageHasOlder": has_older,
        },
    });
    note_limits(&mut result, requested, limit);
    if let (true, Some(oldest)) = (has_older, page.last()) {
        let before = oldest["sequence"].as_i64().unwrap_or(0);
        result["nextCursor"] = json!(encode_cursor(
            "activity",
            &thread_id,
            &fingerprint,
            high_water,
            before
        ));
    }
    Ok(result)
}

/// TypeScript `saint_read_thread_events`: coalesces consecutive updates of one message,
/// scanning up to 10,000 journal rows to fill a page of logical events.
fn read_events(state: &AppState, args: &Value) -> ToolResult {
    let thread_id = required_string(args, "threadId")?;
    require_thread_shell(state, &thread_id)?;
    let event_types = read_string_array(args, "eventTypes")?;
    let fingerprint = filter_fingerprint(&[("eventTypes", Filter::List(&event_types))]);
    let cursor_arg = read_string(args, "cursor", false)?;
    let cursor = decode_cursor(cursor_arg.as_deref(), "event", &thread_id, &fingerprint)?;
    let requested = read_page_limit(args)?;
    let payload_mode = read_string(args, "payloadMode", false)?.unwrap_or("summary".into());
    if !matches!(payload_mode.as_str(), "none" | "summary" | "full") {
        return Err("Argument \"payloadMode\" must be \"none\", \"summary\", or \"full\".".into());
    }
    let limit = if payload_mode == "full" {
        requested.min(DETAILED_EVENT_LIMIT)
    } else {
        requested
    };
    let high_water = match &cursor {
        Some(cursor) => cursor.high_water,
        None => db_read(state, |db| db.thread_event_high_water(&thread_id))?,
    };
    let mut scanned: Vec<Value> = Vec::new();
    let mut scan_before = cursor.as_ref().map(|c| c.before);
    let mut scan_truncated = false;
    while scanned.len() < EVENT_MAX_COALESCING_SCAN {
        let scan_limit = EVENT_SCAN_CHUNK_SIZE.min(EVENT_MAX_COALESCING_SCAN - scanned.len());
        let chunk = db_read(state, |db| {
            db.read_thread_events_page(&DiagnosticPageQuery {
                thread_id: &thread_id,
                through_inclusive: high_water,
                before_exclusive: scan_before,
                limit: scan_limit,
                turn_id: None,
                types: &event_types,
            })
        })?;
        let chunk_len = chunk.len();
        scanned.extend(chunk);
        if chunk_len < scan_limit {
            break;
        }
        scan_before = scanned.last().and_then(|e| e["sequence"].as_i64());
        if group_events(&scanned).len() > limit {
            break;
        }
        if scanned.len() == EVENT_MAX_COALESCING_SCAN {
            scan_truncated = true;
        }
    }
    let logical = shape_events(&scanned, &payload_mode);
    let page = logical[logical.len().saturating_sub(limit)..].to_vec();
    let has_older = logical.len() > limit || scan_truncated;
    let groups = group_events(&scanned);
    let returned_boundary = groups[..groups.len().min(limit)]
        .last()
        .map(|group| group.oldest_sequence);
    let next_before = if scan_truncated && logical.len() <= limit {
        scanned.last().and_then(|e| e["sequence"].as_i64())
    } else {
        returned_boundary
    };
    let mut coverage = json!({
        "source": "orchestration_events",
        "highWaterSequence": high_water,
        "durableSourceComplete": true,
        "pageHasOlder": has_older,
    });
    if scan_truncated {
        coverage["coalescingScanTruncated"] = json!(true);
    }
    let mut result = json!({ "threadId": thread_id, "events": page, "coverage": coverage });
    note_limits(&mut result, requested, limit);
    if let (true, Some(before)) = (has_older, next_before) {
        result["nextCursor"] = json!(encode_cursor(
            "event",
            &thread_id,
            &fingerprint,
            high_water,
            before
        ));
    }
    Ok(result)
}

/// TypeScript `saint_read_thread_runtime_events`.
fn read_runtime_events(state: &AppState, args: &Value) -> ToolResult {
    let thread_id = required_string(args, "threadId")?;
    require_thread_shell(state, &thread_id)?;
    let turn_id = read_string(args, "turnId", false)?;
    let event_types = read_string_array(args, "eventTypes")?;
    let fingerprint = filter_fingerprint(&[
        ("turnId", Filter::Text(turn_id.as_deref())),
        ("eventTypes", Filter::List(&event_types)),
    ]);
    let cursor_arg = read_string(args, "cursor", false)?;
    let cursor = decode_cursor(cursor_arg.as_deref(), "runtime", &thread_id, &fingerprint)?;
    let requested = read_page_limit(args)?;
    let include_details = read_bool(args, "includeDetails")?.unwrap_or(false);
    let limit = if include_details {
        requested.min(DETAILED_EVENT_LIMIT)
    } else {
        requested
    };
    let (retained, oldest_retained, coverage_high) =
        db_read(state, |db| db.runtime_event_coverage(&thread_id))?;
    let high_water = cursor.as_ref().map_or(coverage_high, |c| c.high_water);
    let rows = db_read(state, |db| {
        db.read_runtime_events_page(&DiagnosticPageQuery {
            thread_id: &thread_id,
            through_inclusive: high_water,
            before_exclusive: cursor.as_ref().map(|c| c.before),
            limit: limit + 1,
            turn_id: turn_id.as_deref(),
            types: &event_types,
        })
    })?;
    let has_older = rows.len() > limit;
    let page: Vec<Value> = rows[..rows.len().min(limit)]
        .iter()
        .map(|(sequence, event)| json!({ "sequence": sequence, "event": event }))
        .collect();
    let mut result = json!({
        "threadId": thread_id,
        "events": shape_runtime_events(&page, include_details),
        "coverage": {
            "source": "provider_runtime_events",
            "highWaterSequence": high_water,
            "oldestRetainedSequence": oldest_retained,
            "retainedForThread": retained,
            "globalAcceptedEventCap": RUNTIME_EVENT_RETAIN_ACCEPTED,
            "sourceComplete": false,
            "pageHasOlder": has_older,
        },
    });
    note_limits(&mut result, requested, limit);
    if let (true, Some(oldest)) = (has_older, page.last()) {
        let before = oldest["sequence"].as_i64().unwrap_or(0);
        result["nextCursor"] = json!(encode_cursor(
            "runtime",
            &thread_id,
            &fingerprint,
            high_water,
            before
        ));
    }
    Ok(result)
}

/// Milliseconds since an ISO time, as JavaScript `Date.parse` reads it; `None` if unreadable.
fn age_ms(at: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> Option<i64> {
    let at = chrono::DateTime::parse_from_rfc3339(at?).ok()?;
    Some((now - at.with_timezone(&chrono::Utc)).num_milliseconds())
}

/// TypeScript `projectedLifecycleAgeMs`: time since the later of the session's and the
/// thread's last update; unreadable times count as forever.
fn projected_lifecycle_age_ms(thread: &Value, now: chrono::DateTime<chrono::Utc>) -> i64 {
    let thread_at = thread["updatedAt"].as_str();
    let session_age = age_ms(thread["session"]["updatedAt"].as_str().or(thread_at), now);
    let thread_age = age_ms(thread_at, now);
    match (session_age, thread_age) {
        (Some(session), Some(thread)) => session.min(thread).max(0),
        (Some(age), None) | (None, Some(age)) => age.max(0),
        (None, None) => i64::MAX,
    }
}

/// TypeScript `saint_diagnose_thread`: one bounded forensic snapshot of a thread.
///
/// TypeScript also reports gateway credentials retired by a terminal turn that a provider
/// still presents during a newer turn. Rust drops a turn's credential when the turn ends, so no
/// credential outlives its turn and that finding cannot arise.
fn diagnose_thread(state: &AppState, args: &Value) -> ToolResult {
    let thread_id = required_string(args, "threadId")?;
    require_thread_shell(state, &thread_id)?;
    let detail = db_read(state, |db| db.get_thread_json(&thread_id))?
        .ok_or_else(|| ToolFailure::Text(format!("Thread \"{thread_id}\" was not found.")))?;
    let (activity_high, unsequenced) = db_read(state, |db| db.activity_coverage(&thread_id))?;
    let event_high = db_read(state, |db| db.thread_event_high_water(&thread_id))?;
    let (retained, oldest_retained, runtime_high) =
        db_read(state, |db| db.runtime_event_coverage(&thread_id))?;
    let blockers = db_read(state, |db| {
        db.provider_delivery_blockers(Some(&thread_id), 20)
    })?;
    let incidents = db_read(state, |db| db.list_operational_diagnostics(&thread_id, 50))?;
    let page = |through: i64, limit: usize| DiagnosticPageQuery {
        thread_id: &thread_id,
        through_inclusive: through,
        before_exclusive: None,
        limit,
        turn_id: None,
        types: &[],
    };
    let activities = db_read(state, |db| {
        db.read_activities_page(&page(activity_high, 50))
    })?;
    let events = db_read(state, |db| {
        db.read_thread_events_page(&page(event_high, 100))
    })?;
    let runtime = db_read(state, |db| {
        db.read_runtime_events_page(&page(runtime_high, 100))
    })?;

    let session = &detail["session"];
    let latest_state = detail["latestTurn"]["state"].as_str();
    let mut findings = Vec::new();
    let session_status = session["status"].as_str();
    if matches!(session_status, Some("starting" | "running"))
        && session["activeTurnId"].is_null()
        && latest_state != Some("running")
        && projected_lifecycle_age_ms(&detail, chrono::Utc::now())
            >= RUNTIME_RECONCILIATION_MAX_TURN_AGE_MS
    {
        findings.push(json!({
            "severity": "warning",
            "code": "provider_lifecycle_stale",
            "detail": format!(
                "Session remains '{}' without an active provider turn beyond the recovery grace period; latest turn is '{}'. Check live provider ownership before recovery.",
                session_status.unwrap_or_default(),
                latest_state.unwrap_or("absent")
            ),
        }));
    }
    if let Some(error) = session["lastError"].as_str().filter(|e| !e.is_empty()) {
        findings.push(json!({
            "severity": "error",
            "code": "provider_session_error",
            "detail": error,
        }));
    }
    for blocker in &blockers {
        findings.push(json!({
            "severity": "error",
            "code": "provider_delivery_blocked",
            "detail": format!(
                "Event {} is {} after {} attempt(s).",
                blocker["eventSequence"], blocker["state"].as_str().unwrap_or_default(),
                blocker["attemptCount"]
            ),
        }));
    }
    for incident in incidents.iter().filter(|i| i["severity"] != "info") {
        let code = if incident["code"].is_null() {
            &incident["kind"]
        } else {
            &incident["code"]
        };
        findings.push(json!({
            "severity": incident["severity"],
            "code": code,
            "detail": incident["detail"],
        }));
    }

    let thread = super::thread_read_tools::summarize_thread_detail(
        &detail,
        &json!({ "messageLimit": 20, "maxMessageChars": 2_000 }),
    )?;
    let recent_activity: Vec<Value> = activities
        .iter()
        .rev()
        .map(|a| {
            json!({
                "sequence": a["sequence"],
                "turnId": a["turnId"],
                "kind": a["kind"],
                "tone": a["tone"],
                "summary": a["summary"],
                "createdAt": a["createdAt"],
            })
        })
        .collect();
    let runtime_rows: Vec<Value> = runtime
        .iter()
        .map(|(sequence, event)| json!({ "sequence": sequence, "event": event }))
        .collect();
    let blockers: Vec<Value> = blockers
        .into_iter()
        .map(|mut blocker| {
            blocker["lastError"] = sanitize_diagnostic_value(&blocker["lastError"]);
            blocker["lastReconciliationNote"] =
                sanitize_diagnostic_value(&blocker["lastReconciliationNote"]);
            blocker
        })
        .collect();
    let incidents: Vec<Value> = incidents
        .into_iter()
        .map(|mut incident| {
            incident["detail"] = sanitize_diagnostic_value(&incident["detail"]);
            incident
        })
        .collect();
    Ok(json!({
        "thread": thread,
        "findings": findings,
        "recentActivity": recent_activity,
        "recentEvents": shape_events(&events, "summary"),
        "recentRuntimeEvents": shape_runtime_events(&runtime_rows, false),
        "providerDeliveryBlockers": blockers,
        "operationalIncidents": incidents,
        "coverage": {
            "messages": { "source": "projection_thread_messages", "boundedToNewest": 2_000 },
            "activity": {
                "source": "projection_thread_activities",
                "highWaterSequence": activity_high,
                "sourceComplete": unsequenced == 0,
                "unsequencedCount": unsequenced,
            },
            "events": {
                "source": "orchestration_events",
                "highWaterSequence": event_high,
                "durableSourceComplete": true,
                "returnedNewest": events.len(),
            },
            "operationalIncidents": {
                "source": "operational_diagnostics",
                "retentionDays": 30,
                "globalCap": 10_000,
            },
            "providerRuntimeRawEvents": {
                "included": true,
                "source": "provider_runtime_events",
                "returnedNewest": runtime_rows.len(),
                "highWaterSequence": runtime_high,
                "oldestRetainedSequence": oldest_retained,
                "retainedForThread": retained,
                "globalAcceptedEventCap": RUNTIME_EVENT_RETAIN_ACCEPTED,
                "sourceComplete": false,
                "reason": "Provider runtime events have bounded global retention; absence is not proof that an event never occurred.",
            },
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::features::tests::test_state;

    fn seed(state: &AppState) {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        let now = "2026-12-20T00:00:00.000Z";
        db.upsert_thread(
            "t-d",
            "p-1",
            "Diag",
            r#"{"provider":"codex","model":"gpt-5.4"}"#,
            "approval-required",
            "default",
            None,
            None,
            "local",
            now,
            now,
        )
        .unwrap();
        for (i, (kind, turn)) in [("tool", "u1"), ("approval", "u1"), ("tool", "u2")]
            .iter()
            .enumerate()
        {
            db.insert_thread_activity(
                &format!("a-{i}"),
                "t-d",
                Some(turn),
                "info",
                kind,
                &format!("Activity {i}"),
                r#"{"apiKey":"sk-hidden","ok":1}"#,
                Some(i as i64 + 1),
                now,
            )
            .unwrap();
        }
        db.insert_thread_activity(
            "a-x",
            "t-d",
            None,
            "info",
            "tool",
            "Unsequenced",
            "{}",
            None,
            now,
        )
        .unwrap();
        for (i, turn) in ["u1", "u1", "u2"].iter().enumerate() {
            db.connection()
                .execute(
                    "INSERT INTO provider_runtime_events
                       (event_id, thread_id, turn_id, event_type, event_json, persisted_at)
                     VALUES (?1, 't-d', ?2, 'content.delta', ?3, ?4)",
                    rusqlite::params![
                        format!("r-{i}"),
                        turn,
                        json!({ "eventId": format!("r-{i}"), "type": "content.delta",
                                "provider": "codex", "turnId": turn, "createdAt": now,
                                "payload": { "delta": "hi", "token": "secret" } })
                        .to_string(),
                        now
                    ],
                )
                .unwrap();
        }
    }

    #[test]
    fn activity_pages_are_stable_filtered_and_redacted() {
        let (state, tmp) = test_state();
        seed(&state);
        let page = read_activity(&state, &json!({ "threadId": "t-d", "limit": 2 })).unwrap();
        let rows = page["activities"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["activityId"], "a-1", "newest last");
        assert_eq!(rows[1]["activityId"], "a-2");
        assert_eq!(page["coverage"]["sourceComplete"], false);
        assert_eq!(page["coverage"]["unsequencedCount"], 1);
        assert_eq!(page["coverage"]["highWaterSequence"], 3);
        // A row added after the first page stays out of the pages that continue it.
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .insert_thread_activity(
                "a-new",
                "t-d",
                None,
                "info",
                "tool",
                "Late",
                "{}",
                Some(9),
                "n",
            )
            .unwrap();
        let cursor = page["nextCursor"].as_str().unwrap();
        let older = read_activity(
            &state,
            &json!({ "threadId": "t-d", "limit": 2, "cursor": cursor }),
        )
        .unwrap();
        assert_eq!(older["activities"][0]["activityId"], "a-0");
        assert_eq!(older["coverage"]["highWaterSequence"], 3);
        assert!(older.get("nextCursor").is_none());
        // The cursor is bound to its filters.
        let wrong = read_activity(
            &state,
            &json!({ "threadId": "t-d", "cursor": cursor, "kinds": ["tool"] }),
        );
        assert!(matches!(wrong, Err(ToolFailure::Text(t))
            if t == "Argument \"cursor\" is not a valid activity cursor for thread \"t-d\"."));

        let filtered = read_activity(
            &state,
            &json!({ "threadId": "t-d", "kinds": ["tool"], "turnId": "u1", "includeDetails": true, "limit": 99 }),
        )
        .unwrap();
        assert_eq!(filtered["activities"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["activities"][0]["detail"]["apiKey"], "[redacted]");
        assert_eq!(filtered["requestedLimit"], 99);
        assert_eq!(filtered["appliedLimit"], 50);
        let missing = read_activity(&state, &json!({ "threadId": "nope" }));
        assert!(
            matches!(missing, Err(ToolFailure::Text(t)) if t == "Thread \"nope\" was not found.")
        );
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn runtime_pages_report_retention_and_filter_by_turn() {
        let (state, tmp) = test_state();
        seed(&state);
        let page = read_runtime_events(
            &state,
            &json!({ "threadId": "t-d", "turnId": "u1", "limit": 1 }),
        )
        .unwrap();
        assert_eq!(page["events"][0]["eventId"], "r-1");
        assert_eq!(page["events"][0]["provider"], "codex");
        assert!(!page.to_string().contains("secret"));
        assert_eq!(page["coverage"]["retainedForThread"], 3);
        assert_eq!(page["coverage"]["oldestRetainedSequence"], 1);
        let older = read_runtime_events(
            &state,
            &json!({ "threadId": "t-d", "turnId": "u1", "limit": 1, "includeDetails": true,
                     "cursor": page["nextCursor"] }),
        )
        .unwrap();
        assert_eq!(older["events"][0]["eventId"], "r-0");
        assert_eq!(
            older["events"][0]["detail"]["payload"]["token"],
            "[redacted]"
        );
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn diagnosis_reports_session_errors_incidents_and_retention() {
        let (state, tmp) = test_state();
        seed(&state);
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.connection()
                .execute_batch(
                    "INSERT INTO operational_diagnostics
                       (thread_id, source, diagnostic_kind, severity, code, detail_json, occurred_at)
                     VALUES ('t-d', 'server', 'stream', 'warning', NULL, '{\"token\":\"abc\"}', 'x'),
                            ('t-d', 'server', 'stream', 'info', 'ok', '{}', 'y');",
                )
                .unwrap();
        }
        let report = diagnose_thread(&state, &json!({ "threadId": "t-d" })).unwrap();
        assert_eq!(report["thread"]["threadId"], "t-d");
        assert_eq!(report["thread"]["effectiveMaxMessageChars"], 2_000);
        assert_eq!(report["recentActivity"].as_array().unwrap().len(), 3);
        assert_eq!(report["recentActivity"][2]["summary"], "Activity 2");
        assert_eq!(report["recentRuntimeEvents"].as_array().unwrap().len(), 3);
        assert!(report["recentRuntimeEvents"][0].get("detail").is_none());
        // Only non-info incidents become findings; the code falls back to the kind.
        let findings = report["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0]["code"], "stream");
        assert_eq!(
            report["operationalIncidents"][1]["detail"]["token"],
            "[redacted]"
        );
        let coverage = &report["coverage"];
        assert_eq!(coverage["activity"]["unsequencedCount"], 1);
        assert_eq!(coverage["providerRuntimeRawEvents"]["retainedForThread"], 3);
        assert_eq!(
            coverage["providerRuntimeRawEvents"]["globalAcceptedEventCap"],
            512
        );
        assert_eq!(coverage["events"]["returnedNewest"], 0);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn stale_lifecycle_age_uses_the_later_update() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-20T01:00:00.000Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let thread = json!({
            "updatedAt": "2026-12-20T00:50:00.000Z",
            "session": { "updatedAt": "2026-12-20T00:00:00.000Z" },
        });
        assert_eq!(projected_lifecycle_age_ms(&thread, now), 10 * 60_000);
        assert_eq!(projected_lifecycle_age_ms(&json!({}), now), i64::MAX);
    }

    #[test]
    fn fingerprints_and_cursors_match_typescript() {
        let kinds = vec!["b".to_string(), "a".to_string(), "b".to_string()];
        assert_eq!(
            filter_fingerprint(&[
                ("turnId", Filter::Text(None)),
                ("kinds", Filter::List(&kinds))
            ]),
            r#"[["kinds",["a","b"]],["turnId",null]]"#
        );
        // Buffer.from('{"version":1,...}').toString("base64url") in Node.
        let cursor = encode_cursor("event", "t", "[]", 7, 3);
        let text = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&cursor)
            .unwrap();
        assert_eq!(
            String::from_utf8(text).unwrap(),
            r#"{"version":1,"kind":"event","threadId":"t","filterFingerprint":"[]","highWaterSequence":7,"beforeSequence":3}"#
        );
        assert!(decode_cursor(Some(&cursor), "event", "t", "[]")
            .unwrap()
            .is_some());
        let backwards = encode_cursor("event", "t", "[]", 3, 7);
        assert!(decode_cursor(Some(&backwards), "event", "t", "[]").is_err());
    }
}
