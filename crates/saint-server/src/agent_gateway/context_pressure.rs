//! Context-window fill from a thread's `context-window.updated` activities, and the
//! `saint_fork_continue` suggestion once it reaches 70% (TypeScript `contextPressure.ts`,
//! `forkContinue.ts` `contextUsedFraction` and `AgentGateway.resolveThreadContextPressure`).
//!

use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Value};

use super::GatewayCaller;
use crate::AppState;

/// TypeScript `FORK_CONTINUE_CONTEXT_THRESHOLD`.
const FORK_CONTINUE_CONTEXT_THRESHOLD: f64 = 0.7;
const CONTEXT_ACTIVITY_LIMIT: usize = 4;
const SURFACED_HINTS_MAX: usize = 512;

/// Thread and turn keys that already got the hint (TypeScript `surfacedContextPressureHints`).
static SURFACED_HINTS: LazyLock<Mutex<VecDeque<String>>> = LazyLock::new(Default::default);

/// TypeScript `contextUsedFraction`.
fn context_used_fraction(payload: &Value) -> Option<f64> {
    if payload["compactsAutomatically"] == true {
        return None;
    }
    if let Some(percent) = payload["usedPercent"].as_f64() {
        return Some(percent / 100.0);
    }
    let used = payload["usedTokens"].as_f64()?;
    let max = payload["maxTokens"].as_f64().filter(|max| *max > 0.0)?;
    Some(used / max)
}

fn is_completed_compaction(kind: &str, tone: &str, payload: &Value) -> bool {
    kind == "context-compaction"
        && tone != "error"
        && payload
            .get("status")
            .map_or(true, |status| status == "completed")
}

/// A JSON number like JavaScript writes it: `70`, not `70.0`.
fn js_number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// TypeScript `evaluateThreadContextPressure` over newest-first `(kind, tone, payload)` rows.
fn evaluate(
    activities: &[(String, String, Value)],
    fork_continue_available: bool,
    via_tool_dispatch: bool,
) -> Option<Value> {
    for (kind, tone, payload) in activities {
        if is_completed_compaction(kind, tone, payload) {
            return None;
        }
        if kind != "context-window.updated" {
            continue;
        }
        let fraction = context_used_fraction(payload).filter(|f| f.is_finite())?;
        let clamped = fraction.clamp(0.0, 1.0);
        let used_percent = (clamped * 1000.0).round() / 10.0;
        let threshold_percent = (FORK_CONTINUE_CONTEXT_THRESHOLD * 100.0).round();
        let suggest = clamped >= FORK_CONTINUE_CONTEXT_THRESHOLD && fork_continue_available;
        let mut pressure = json!({
            "usedPercent": js_number(used_percent),
            "thresholdPercent": js_number(threshold_percent),
            "suggestForkContinue": suggest,
        });
        if suggest {
            let invocation = if via_tool_dispatch {
                "saint_tool_call({ name: \"saint_fork_continue\", arguments: { reason: \"context full\" } })"
            } else {
                "saint_fork_continue({ reason: \"context full\" })"
            };
            pressure["hint"] = json!(format!(
                "[Saint context {used_percent}% >= {threshold_percent}%] Context window is getting full. Call {invocation} at a clean stopping point to carry this work into a fresh session without losing progress."
            ));
        }
        return Some(pressure);
    }
    None
}

/// TypeScript `resolveThreadContextPressure`: `saint_fork_continue` is offered to callers that
/// may write threads.
pub(super) fn thread_context_pressure(state: &AppState, caller: &GatewayCaller) -> Option<Value> {
    let activities = super::automation_tools::db_read(state, |db| {
        db.list_recent_context_activities(&caller.thread_id, CONTEXT_ACTIVITY_LIMIT)
    })
    .ok()?;
    let fork_continue_available =
        super::caller_capabilities(state, caller).contains(&"thread:write");
    // `saint_fork_continue` is in the hidden flow group unless the caller runs a flow step;
    // TypeScript names it directly for Claude regardless.
    let shell = super::require_thread_shell(state, &caller.thread_id).ok()?;
    let provider = shell["session"]["providerName"]
        .as_str()
        .or_else(|| shell["modelSelection"]["provider"].as_str());
    let via_tool_dispatch = provider != Some("claudeAgent")
        && !super::tool_disclosure::is_flow_step(state, &caller.thread_id);
    evaluate(&activities, fork_continue_available, via_tool_dispatch)
}

/// The hint a successful tool result carries, once per caller thread and turn (TypeScript
/// `resolveContextPressureHint`). `saint_fork_continue` and `saint_context` never carry it.
pub(crate) fn context_pressure_hint(
    state: &AppState,
    caller: Option<&GatewayCaller>,
    tool_name: &str,
) -> Option<String> {
    let caller = caller?;
    if matches!(tool_name, "saint_fork_continue" | "saint_context")
        || !super::caller_capabilities(state, caller).contains(&"thread:write")
    {
        return None;
    }
    let key = format!(
        "{}:{}",
        caller.thread_id,
        caller.turn_id.as_deref().unwrap_or("no-turn")
    );
    if SURFACED_HINTS.lock().ok()?.contains(&key) {
        return None;
    }
    let hint = thread_context_pressure(state, caller)?["hint"]
        .as_str()?
        .to_string();
    let mut surfaced = SURFACED_HINTS.lock().ok()?;
    while surfaced.len() >= SURFACED_HINTS_MAX {
        surfaced.pop_front();
    }
    surfaced.push_back(key);
    Some(hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, tone: &str, payload: Value) -> (String, String, Value) {
        (kind.into(), tone.into(), payload)
    }

    #[test]
    fn pressure_evaluates_like_typescript() {
        let window = |payload| row("context-window.updated", "info", payload);
        assert_eq!(
            evaluate(
                &[window(json!({"usedTokens": 145, "maxTokens": 200}))],
                true,
                false
            ),
            Some(json!({
                "usedPercent": 72.5,
                "thresholdPercent": 70,
                "suggestForkContinue": true,
                "hint": "[Saint context 72.5% >= 70%] Context window is getting full. Call saint_fork_continue({ reason: \"context full\" }) at a clean stopping point to carry this work into a fresh session without losing progress.",
            }))
        );
        assert_eq!(
            evaluate(&[window(json!({"usedPercent": 40}))], true, false),
            Some(json!({"usedPercent": 40, "thresholdPercent": 70, "suggestForkContinue": false}))
        );
        assert_eq!(
            evaluate(&[window(json!({"usedPercent": 90}))], false, false).unwrap()
                ["suggestForkContinue"],
            false
        );
        // Auto-compacting providers and raw payloads report nothing.
        assert_eq!(
            evaluate(
                &[window(
                    json!({"usedPercent": 90, "compactsAutomatically": true})
                )],
                true,
                false
            ),
            None
        );
        assert_eq!(evaluate(&[window(json!({"usage": {}}))], true, false), None);
        // A completed compaction newer than the sample clears it; a failed one does not.
        let sample = window(json!({"usedPercent": 90}));
        assert_eq!(
            evaluate(
                &[row("context-compaction", "info", json!({})), sample.clone()],
                true,
                false
            ),
            None
        );
        assert!(evaluate(
            &[
                row("context-compaction", "error", json!({})),
                sample.clone()
            ],
            true,
            false
        )
        .is_some());
        assert!(evaluate(
            &[
                row("context-compaction", "info", json!({"status": "started"})),
                sample
            ],
            true,
            false
        )
        .is_some());
    }

    #[tokio::test]
    async fn saint_context_and_tool_results_report_pressure() {
        use super::super::fast_file_tools::tests::{call_with, setup};
        let (state, _tmp, _root) = setup();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            for (id, sequence, used) in [("a-1", 1, 20), ("a-2", 2, 150)] {
                db.insert_thread_activity(
                    id,
                    "t-1",
                    Some("t-1:turn"),
                    "info",
                    "context-window.updated",
                    "Context window updated",
                    &json!({"usedTokens": used, "maxTokens": 200}).to_string(),
                    Some(sequence),
                    "2026-01-01T00:00:00.000Z",
                )
                .unwrap();
            }
        }
        let result = call_with(&state, "t-1", true, "saint_context", json!({})).await;
        let body: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["contextPressure"]["usedPercent"], 75);
        assert_eq!(body["contextPressure"]["suggestForkContinue"], true);

        let caller = GatewayCaller {
            thread_id: "t-1".into(),
            turn_id: Some("t-1:turn".into()),
            workspace_write: true,
            background_turn: None,
        };
        assert_eq!(
            context_pressure_hint(&state, Some(&caller), "saint_context"),
            None
        );
        let hint = context_pressure_hint(&state, Some(&caller), "saint_repo_map").unwrap();
        assert!(hint.starts_with("[Saint context 75% >= 70%]"));
        // A Codex caller outside a flow reaches the hidden flow group through the dispatcher.
        assert!(hint.contains("saint_tool_call({ name: \"saint_fork_continue\""));
        // Once per thread and turn.
        assert_eq!(
            context_pressure_hint(&state, Some(&caller), "saint_repo_map"),
            None
        );
    }
}
