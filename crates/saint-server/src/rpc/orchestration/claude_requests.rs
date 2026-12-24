//! What a running Claude process asks Saint (TypeScript `canUseTool` in `ClaudeAdapter.ts`):
//! permission to use a tool, answers to its questions, and what to do with a finished plan.
//!
//! Claude sends `can_use_tool` control requests and may have several open at once, so a request
//! waits for the user beside the turn's output instead of holding it up.

use std::collections::HashMap;

use serde_json::{json, Map, Value};
use tokio::task::JoinSet;
use uuid::Uuid;

use super::emit_activity;
use crate::{provider_requests as requests, AppState};

const CANCELLED: &str = "User cancelled tool execution.";
const PLAN_CAPTURED: &str = "The client captured your proposed plan. Stop here and wait for the user's feedback or implementation request in a later turn.";

/// Tools with their own place in the transcript, so they get no tool rows.
pub(super) fn is_client_surfaced_tool(name: &str) -> bool {
    matches!(name, "AskUserQuestion" | "ExitPlanMode")
}

/// The turn that asks, and the access it runs with.
#[derive(Clone, Copy)]
pub(super) struct Asker<'a> {
    pub state: &'a AppState,
    pub thread_id: &'a str,
    pub turn_id: &'a str,
    pub runtime_mode: &'a str,
    pub saint_tools: requests::SaintTools,
}

pub(super) enum Answer {
    Decision(String),
    Answers(Value),
}

struct Open {
    request_id: String,
    tool_use_id: Value,
    input: Value,
    kind: Kind,
}

enum Kind {
    Approval {
        request_type: &'static str,
        suggestions: Value,
    },
    Question {
        questions: Value,
    },
}

/// The open requests of one turn, by Claude's request id.
#[derive(Default)]
pub(super) struct ClaudeRequests {
    open: HashMap<String, Open>,
    waiting: JoinSet<(String, Option<Answer>)>,
}

/// An answer for Claude and the activity that records it.
pub(super) struct Reply {
    pub frame: String,
    request_id: String,
    kind: &'static str,
    activity: Value,
}

impl ClaudeRequests {
    /// Handles a `control_request` or `control_cancel_request` line. Returns what to write back
    /// at once; a request that waits for the user is answered by [`Self::answered`].
    pub async fn on_line(
        &mut self,
        asker: Asker<'_>,
        allow_all: bool,
        line: &Value,
    ) -> Option<String> {
        let control_id = line["request_id"].as_str()?;
        if line["type"] == "control_cancel_request" {
            if let Some(open) = self.open.remove(control_id) {
                let runtime = &asker.state.turn_runtime;
                runtime
                    .withdraw_pending(asker.state, asker.thread_id, &open.request_id)
                    .await;
            }
            return None;
        }
        let request = &line["request"];
        if request["subtype"] != "can_use_tool" {
            let subtype = request["subtype"].as_str().unwrap_or("unknown");
            let error = format!("Unsupported control request: {subtype}");
            return Some(frame(json!({
                "subtype": "error", "request_id": control_id, "error": error,
            })));
        }
        let tool = request["tool_name"].as_str().unwrap_or("tool");
        let input = &request["input"];
        let tool_use_id = &request["tool_use_id"];
        let now = |result: Value| Some(permission(control_id, tool_use_id, result));
        let kind = match tool {
            "AskUserQuestion" => match questions(input) {
                Some(questions) => Kind::Question { questions },
                None => return now(deny("The question could not be shown to the user.")),
            },
            "ExitPlanMode" => {
                let plan = input["plan"].as_str().unwrap_or_default();
                crate::proposed_plans::propose(asker.state, asker.thread_id, asker.turn_id, plan);
                return now(deny(PLAN_CAPTURED));
            }
            _ if is_allowed(asker, allow_all, tool) => {
                return now(json!({ "behavior": "allow", "updatedInput": input }));
            }
            _ => Kind::Approval {
                request_type: requests::claude_request_type(tool),
                suggestions: request["permission_suggestions"].clone(),
            },
        };
        let request_id = Uuid::new_v4().to_string();
        let runtime = &asker.state.turn_runtime;
        let control = control_id.to_string();
        let (state, thread_id, turn_id) = (asker.state, asker.thread_id, asker.turn_id);
        let (tone, activity, summary, payload) = match &kind {
            Kind::Approval {
                request_type,
                suggestions,
            } => {
                let rx = runtime
                    .register_pending_approval(state, thread_id, turn_id, &request_id, request_type)
                    .await;
                let Some(rx) = rx else {
                    return now(deny(CANCELLED));
                };
                self.waiting
                    .spawn(async move { (control, rx.await.ok().map(Answer::Decision)) });
                let detail = requests::claude_request_detail(tool, input);
                let lasting = suggestions.as_array().is_some_and(|list| !list.is_empty());
                let args = json!({
                    "toolName": tool, "input": input, "sessionApprovalAvailable": lasting,
                });
                let payload =
                    requests::approval_requested(&request_id, request_type, Some(&detail), &args);
                let summary = requests::approval_summary(request_type).to_string();
                ("approval", "approval.requested", summary, payload)
            }
            Kind::Question { questions } => {
                let rx = runtime
                    .register_pending_user_input(state, thread_id, turn_id, &request_id)
                    .await;
                let Some(rx) = rx else {
                    return now(deny(CANCELLED));
                };
                self.waiting
                    .spawn(async move { (control, rx.await.ok().map(Answer::Answers)) });
                let payload = json!({ "requestId": request_id, "questions": questions });
                let summary = "User input requested".to_string();
                ("info", "user-input.requested", summary, payload)
            }
        };
        emit_activity(state, thread_id, turn_id, tone, activity, &summary, payload);
        self.open.insert(
            control_id.to_string(),
            Open {
                request_id,
                tool_use_id: tool_use_id.clone(),
                input: input.clone(),
                kind,
            },
        );
        None
    }

    /// Whether a request waits for the user.
    pub fn is_open(&self) -> bool {
        !self.open.is_empty()
    }

    /// Refuses what still waits for the user.
    pub fn refuse_all(&mut self) -> Vec<String> {
        self.waiting = JoinSet::new();
        let open = self.open.drain();
        open.map(|(control_id, open)| permission(&control_id, &open.tool_use_id, deny(CANCELLED)))
            .collect()
    }

    /// Waits for the user to answer a request; never returns while none is open.
    pub async fn answered(&mut self) -> (String, Option<Answer>) {
        match self.waiting.join_next().await {
            Some(Ok(answered)) => answered,
            _ => std::future::pending().await,
        }
    }

    /// Turns the user's answer into Claude's. `allow_all` is set when the user stops being
    /// asked for the rest of this process.
    pub fn reply(
        &mut self,
        runtime_mode: &str,
        allow_all: &mut bool,
        control_id: &str,
        answer: Option<Answer>,
    ) -> Option<Reply> {
        let open = self.open.remove(control_id)?;
        let (kind, result, activity) = match (open.kind, answer) {
            (
                Kind::Approval {
                    request_type,
                    suggestions,
                },
                Some(Answer::Decision(decision)),
            ) => {
                let for_session = decision == "acceptForSession";
                // A tool grant stays with that tool, through Claude's own suggestions.
                *allow_all |=
                    for_session && runtime_mode != "auto" && requests::widens_session(request_type);
                let result = if for_session || decision == "accept" {
                    let mut result = json!({ "behavior": "allow", "updatedInput": open.input });
                    if for_session && suggestions.is_array() {
                        result["updatedPermissions"] = suggestions;
                    }
                    result
                } else if decision == "cancel" {
                    deny(CANCELLED)
                } else {
                    deny("User declined tool execution.")
                };
                let activity =
                    requests::approval_resolved(&open.request_id, request_type, &decision);
                ("approval", result, activity)
            }
            (Kind::Question { questions }, Some(Answer::Answers(answers))) => {
                let answers = answers_by_question(&open.input, &questions, &answers);
                let activity = json!({ "requestId": open.request_id, "answers": answers });
                let input = json!({ "questions": open.input["questions"], "answers": answers });
                let result = json!({ "behavior": "allow", "updatedInput": input });
                ("userInput", result, activity)
            }
            // The turn ended or Claude withdrew the request, which already settled it.
            _ => return None,
        };
        Some(Reply {
            frame: permission(control_id, &open.tool_use_id, result),
            request_id: open.request_id,
            kind,
            activity,
        })
    }
}

impl Reply {
    /// Records that Claude got the answer, or that it did not.
    pub fn settle(self, asker: Asker<'_>, sent: Result<(), String>) {
        let (state, thread_id, turn_id) = (asker.state, asker.thread_id, asker.turn_id);
        let request = Some(self.request_id.as_str());
        let settled = crate::provider_runtime::settle_response(
            state, thread_id, turn_id, self.kind, request, sent,
        );
        if settled.is_err() {
            return;
        }
        let (tone, activity, summary) = match self.kind {
            "approval" => ("approval", "approval.resolved", "Approval resolved"),
            _ => ("info", "user-input.resolved", "User input submitted"),
        };
        emit_activity(
            state,
            thread_id,
            turn_id,
            tone,
            activity,
            summary,
            self.activity,
        );
    }
}

fn is_allowed(asker: Asker<'_>, allow_all: bool, tool: &str) -> bool {
    let saint = tool.strip_prefix("mcp__saint__");
    asker.runtime_mode == "full-access"
        || allow_all
        || saint.is_some_and(|tool| asker.saint_tools.allow(tool))
}

/// The answer to a request that comes between two turns; `None` when it takes one.
pub(super) fn answer_without_turn(
    asker: Asker<'_>,
    allow_all: bool,
    line: &Value,
) -> Option<String> {
    let request = &line["request"];
    let tool = request["tool_name"].as_str().unwrap_or("tool");
    let allowed = request["subtype"] == "can_use_tool"
        && !is_client_surfaced_tool(tool)
        && is_allowed(asker, allow_all, tool);
    let result = json!({ "behavior": "allow", "updatedInput": request["input"] });
    allowed.then(|| {
        permission(
            line["request_id"].as_str().unwrap_or_default(),
            &request["tool_use_id"],
            result,
        )
    })
}

fn deny(message: &str) -> Value {
    json!({ "behavior": "deny", "message": message })
}

fn permission(control_id: &str, tool_use_id: &Value, mut result: Value) -> String {
    if tool_use_id.is_string() {
        result["toolUseID"] = tool_use_id.clone();
    }
    success(&json!(control_id), result)
}

/// The line that answers the control request `id`.
pub(super) fn success(id: &Value, response: Value) -> String {
    frame(json!({ "subtype": "success", "request_id": id, "response": response }))
}

fn frame(response: Value) -> String {
    format!(
        "{}\n",
        json!({ "type": "control_response", "response": response })
    )
}

/// `AskUserQuestion` questions have no id: the header names them, unless two share it.
fn questions(input: &Value) -> Option<Value> {
    let mut seen = Vec::new();
    let mut questions = input["questions"].clone();
    for (index, question) in questions.as_array_mut()?.iter_mut().enumerate() {
        if !question.is_object() {
            continue;
        }
        let header = question["header"].as_str().map(str::trim).unwrap_or("");
        let id = if header.is_empty() || seen.contains(&header.to_string()) {
            format!("q-{index}")
        } else {
            header.to_string()
        };
        if header.is_empty() {
            question["header"] = json!(format!("Question {}", index + 1));
        }
        question["id"] = json!(id);
        seen.push(id);
    }
    requests::codex_questions(&json!({ "questions": questions }))
}

/// Claude looks answers up by the text of the question, exactly as it wrote it.
fn answers_by_question(input: &Value, questions: &Value, answers: &Value) -> Value {
    let mut out = Map::new();
    for (key, answer) in answers.as_object().into_iter().flatten() {
        let question = questions
            .as_array()
            .into_iter()
            .flatten()
            .find(|question| question["id"] == *key);
        let text = question.and_then(|question| {
            let asked = input["questions"].as_array()?.iter();
            asked
                .filter_map(|original| original["question"].as_str())
                .find(|original| question["question"] == original.trim())
        });
        let chosen: Vec<&str> = answer["answers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        out.insert(text.unwrap_or(key).to_string(), json!(chosen.join(", ")));
    }
    Value::Object(out)
}

#[cfg(all(test, unix))]
#[path = "claude_requests_tests.rs"]
mod tests;
