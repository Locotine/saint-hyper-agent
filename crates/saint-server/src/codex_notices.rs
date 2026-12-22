//! What a Codex app server reports besides the conversation: notices for the transcript, and
//! the collaboration mode Saint asks for (TypeScript `CodexAdapter.ts` and
//! `buildCodexCollaborationMode`).

use serde_json::{json, Value};

const PLAN_MODE: &str = include_str!("codex_plan_mode.txt");
const DEFAULT_MODE: &str = include_str!("codex_default_mode.txt");

/// The `collaborationMode` of a turn. It outranks the turn's own model and effort, so it names
/// what the turn runs with; `opened` is the answer to `thread/start` or `thread/resume`. `None`
/// when the model is unknown, which only a Codex without collaboration modes leaves out.
pub(crate) fn collaboration_mode(
    plan: bool,
    model: Option<&str>,
    effort: Option<&str>,
    opened: &Value,
) -> Option<Value> {
    let model = model.or_else(|| opened["model"].as_str())?;
    Some(json!({
        "mode": if plan { "plan" } else { "default" },
        "settings": {
            "model": model,
            "reasoning_effort": effort.or_else(|| opened["reasoningEffort"].as_str()),
            "developer_instructions": if plan { PLAN_MODE } else { DEFAULT_MODE },
        },
    }))
}

/// A transcript activity: tone, kind, summary and payload.
pub(crate) type Notice = (&'static str, &'static str, String, Value);

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

pub(crate) fn warning(message: &str, summary: &str, params: &Value, extra: Value) -> Notice {
    let message: String = message.chars().take(2_000).collect();
    let mut payload = json!({
        "message": message,
        "detail": message,
        "data": crate::thread_diagnostics::sanitize_diagnostic_value(params),
    });
    if let (Some(payload), Some(extra)) = (payload.as_object_mut(), extra.as_object()) {
        payload.extend(extra.clone());
    }
    ("info", "runtime.warning", summary.to_string(), payload)
}

/// The row for a conversation being summarized to fit, or done with it.
pub(crate) fn compaction(done: bool) -> Notice {
    let (summary, status) = if done {
        ("Context compacted", "completed")
    } else {
        ("Compacting context", "inProgress")
    };
    let payload = json!({ "itemType": "context_compaction", "status": status });
    ("info", "context-compaction", summary.to_string(), payload)
}

/// The activity a notification of the turn's own conversation shows, if any.
pub(crate) fn notice(method: &str, params: &Value) -> Option<Notice> {
    let kind = params.pointer("/item/type").and_then(Value::as_str);
    Some(match method {
        "turn/plan/updated" => (
            "info",
            crate::task_lists::KIND,
            crate::task_lists::SUMMARY.to_string(),
            crate::task_lists::from_codex_plan(params),
        ),
        "account/rateLimits/updated" => {
            let mut payload = params.as_object().filter(|map| !map.is_empty())?.clone();
            payload.insert("provider".into(), json!("codex"));
            (
                "info",
                "account.rate-limits.updated",
                "Rate limits updated".to_string(),
                Value::Object(payload),
            )
        }
        "model/rerouted" => {
            let from = params["fromModel"].as_str().unwrap_or("unknown");
            let to = params["toModel"].as_str().unwrap_or("unknown");
            let reason: String = params["reason"]
                .as_str()
                .unwrap_or("unknown")
                .chars()
                .take(500)
                .collect();
            (
                "info",
                "model.rerouted",
                format!("Model switched: {from} -> {to}"),
                json!({ "fromModel": from, "toModel": to, "detail": reason }),
            )
        }
        "warning" | "guardianWarning" => {
            let message = text(&params["message"]).unwrap_or("Codex runtime warning");
            if method == "guardianWarning"
                && message.starts_with("Automatic approval review approved (")
            {
                return None;
            }
            let native = json!({ "nativeEventType": format!("codex.{method}") });
            warning(message, "Runtime warning", params, native)
        }
        // An error Codex retries is progress; a final one also fails the turn.
        "error" if params["willRetry"] == true => {
            let message = text(&params["error"]["message"]).unwrap_or("Provider runtime error");
            let extra = json!({ "willRetry": true });
            warning(message, "Provider retrying", params, extra)
        }
        "item/started" if kind == Some("contextCompaction") => compaction(false),
        "item/completed" if kind == Some("contextCompaction") => compaction(true),
        _ => return None,
    })
}

/// The plan of a turn in plan mode. Codex streams it and then sends it whole; the completed
/// item is authoritative, and the stream is what is left when a turn ends before it.
#[derive(Default)]
pub(crate) struct PlanDraft(String);

impl PlanDraft {
    /// Takes a notification in; returns the plan once it is complete.
    pub fn on_notification(&mut self, method: &str, params: &Value) -> Option<String> {
        match method {
            "item/plan/delta" => {
                self.0
                    .push_str(params["delta"].as_str().unwrap_or_default());
                None
            }
            "item/completed" if params["item"]["type"] == "plan" => {
                let streamed = std::mem::take(&mut self.0);
                let whole = text(&params["item"]["text"]).map(ToString::to_string);
                whole.or(Some(streamed)).filter(|plan| !plan.is_empty())
            }
            "turn/completed" => Some(std::mem::take(&mut self.0)).filter(|plan| !plan.is_empty()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collaboration_mode_names_what_the_turn_runs_with() {
        let opened = json!({ "model": "gpt-a", "reasoningEffort": "low" });
        let mode = collaboration_mode(true, None, None, &opened).unwrap();
        assert_eq!(mode["mode"], "plan");
        assert_eq!(mode["settings"]["model"], "gpt-a");
        assert_eq!(mode["settings"]["reasoning_effort"], "low");
        let mode = collaboration_mode(false, Some("gpt-b"), Some("high"), &opened).unwrap();
        assert_eq!(mode["mode"], "default");
        assert_eq!(mode["settings"]["model"], "gpt-b");
        assert_eq!(mode["settings"]["reasoning_effort"], "high");
        assert_eq!(collaboration_mode(true, None, None, &json!({})), None);
    }

    #[test]
    fn notices_follow_the_typescript_summaries() {
        let summary = |method: &str, params: Value| notice(method, &params).map(|n| n.2);
        let approved = json!({ "message": "Automatic approval review approved (low)" });
        assert_eq!(summary("guardianWarning", approved), None);
        assert_eq!(
            summary(
                "model/rerouted",
                json!({ "fromModel": "a", "toModel": "b" })
            )
            .unwrap(),
            "Model switched: a -> b"
        );
        let retry = json!({ "error": { "message": "busy" }, "willRetry": true });
        assert_eq!(notice("error", &retry).unwrap().3["message"], "busy");
        assert_eq!(
            summary("error", json!({ "error": { "message": "x" } })),
            None
        );
        assert_eq!(summary("account/rateLimits/updated", json!({})), None);
        let compaction = json!({ "item": { "type": "contextCompaction" } });
        assert_eq!(
            summary("item/completed", compaction).unwrap(),
            "Context compacted"
        );
    }

    #[test]
    fn an_unfinished_plan_is_kept() {
        let mut draft = PlanDraft::default();
        let delta = |text: &str| json!({ "delta": text });
        let done = json!({ "item": { "type": "plan", "text": "# Whole" } });
        assert_eq!(
            draft.on_notification("item/plan/delta", &delta("# Wh")),
            None
        );
        assert_eq!(
            draft.on_notification("item/completed", &done).as_deref(),
            Some("# Whole")
        );
        assert_eq!(draft.on_notification("turn/completed", &Value::Null), None);
        draft.on_notification("item/plan/delta", &delta("# Half"));
        assert_eq!(
            draft
                .on_notification("turn/completed", &Value::Null)
                .as_deref(),
            Some("# Half")
        );
    }
}
