//! The approvals and questions a provider has open with the user during one turn.
//!
//! A provider may have several open at once, so they wait beside the turn's output instead of
//! holding it up.

use std::{collections::HashMap, sync::Arc};

use serde_json::{json, Value};
use tokio::task::JoinSet;
use uuid::Uuid;

use super::{claude_requests::Answer, emit_activity};
use crate::{provider_requests as requests, AppState};

/// The turn that asks.
#[derive(Clone, Copy)]
pub(super) struct Asker<'a> {
    pub state: &'a Arc<AppState>,
    pub thread_id: &'a str,
    pub turn_id: &'a str,
}

/// The turn is over, so nobody can be asked.
#[derive(Debug)]
pub(super) struct TurnOver;

#[derive(Clone, Copy)]
enum Kind {
    Approval(&'static str),
    Question,
}

/// A request that waits for the user. `data` is what the provider needs to get its answer.
struct Open<T> {
    request_id: String,
    kind: Kind,
    data: T,
}

/// The open requests of one turn, by the provider's own id.
pub(super) struct UserRequests<T> {
    open: HashMap<String, Open<T>>,
    waiting: JoinSet<(String, Option<Answer>)>,
}

/// What the user said, to be sent to the provider and then recorded with [`Answered::settle`].
pub(super) struct Answered<T> {
    pub data: T,
    /// A decision, or the answers in Codex's `{ id: { answers: [..] } }` form.
    pub answer: Answer,
    request_id: String,
    kind: Kind,
}

impl<T> Default for UserRequests<T> {
    fn default() -> Self {
        Self {
            open: HashMap::new(),
            waiting: JoinSet::new(),
        }
    }
}

impl<T> UserRequests<T> {
    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    pub fn contains(&self, key: &str) -> bool {
        self.open.contains_key(key)
    }

    pub async fn approve(
        &mut self,
        asker: Asker<'_>,
        key: String,
        request_type: &'static str,
        detail: &str,
        params: &Value,
        data: T,
    ) -> Result<(), TurnOver> {
        let Asker {
            state,
            thread_id,
            turn_id,
        } = asker;
        let request_id = format!("apr-{}", Uuid::new_v4());
        let runtime = &state.turn_runtime;
        let answer = runtime
            .register_pending_approval(state, thread_id, turn_id, &request_id, request_type)
            .await
            .ok_or(TurnOver)?;
        let waited = key.clone();
        self.waiting
            .spawn(async move { (waited, answer.await.ok().map(Answer::Decision)) });
        let payload = requests::approval_requested(&request_id, request_type, Some(detail), params);
        let summary = requests::approval_summary(request_type);
        let kind = "approval.requested";
        emit_activity(
            state, thread_id, turn_id, "approval", kind, summary, payload,
        );
        self.insert(key, request_id, Kind::Approval(request_type), data);
        Ok(())
    }

    pub async fn question(
        &mut self,
        asker: Asker<'_>,
        key: String,
        questions: &Value,
        data: T,
    ) -> Result<(), TurnOver> {
        let Asker {
            state,
            thread_id,
            turn_id,
        } = asker;
        let request_id = Uuid::new_v4().to_string();
        let runtime = &state.turn_runtime;
        let answer = runtime
            .register_pending_user_input(state, thread_id, turn_id, &request_id)
            .await
            .ok_or(TurnOver)?;
        let waited = key.clone();
        self.waiting
            .spawn(async move { (waited, answer.await.ok().map(Answer::Answers)) });
        let payload = json!({ "requestId": request_id, "questions": questions });
        let summary = "User input requested";
        let kind = "user-input.requested";
        emit_activity(state, thread_id, turn_id, "info", kind, summary, payload);
        self.insert(key, request_id, Kind::Question, data);
        Ok(())
    }

    fn insert(&mut self, key: String, request_id: String, kind: Kind, data: T) {
        let open = Open {
            request_id,
            kind,
            data,
        };
        self.open.insert(key, open);
    }

    /// The user's next answer. Never returns while nothing is open.
    pub async fn answered(&mut self) -> Answered<T> {
        loop {
            let Some(waited) = self.waiting.join_next().await else {
                std::future::pending::<()>().await;
                continue;
            };
            let Ok((key, answer)) = waited else { continue };
            // One the provider took back is no longer open.
            let Some(open) = self.open.remove(&key) else {
                continue;
            };
            let answer = match (open.kind, answer) {
                (Kind::Approval(_), Some(answer @ Answer::Decision(_)))
                | (Kind::Question, Some(answer @ Answer::Answers(_))) => answer,
                (Kind::Approval(_), _) => Answer::Decision("cancel".into()),
                (Kind::Question, _) => Answer::Answers(json!({})),
            };
            return Answered {
                data: open.data,
                answer,
                request_id: open.request_id,
                kind: open.kind,
            };
        }
    }

    /// Takes back a request the provider no longer waits for.
    pub async fn withdraw(&mut self, asker: Asker<'_>, key: &str) {
        if let Some(open) = self.open.remove(key) {
            let runtime = &asker.state.turn_runtime;
            runtime
                .withdraw_pending(asker.state, asker.thread_id, &open.request_id)
                .await;
        }
    }

    /// Closes every request, for a turn that ends. The turn's end records them.
    pub fn drain(&mut self) -> Vec<(T, Answer)> {
        let open = std::mem::take(&mut self.open).into_values();
        open.map(|open| {
            let answer = match open.kind {
                Kind::Approval(_) => Answer::Decision("cancel".into()),
                Kind::Question => Answer::Answers(json!({})),
            };
            (open.data, answer)
        })
        .collect()
    }
}

/// Whether the user answered any question.
pub(super) fn answered_any(answers: &Value) -> bool {
    answers
        .as_object()
        .is_some_and(|answers| !answers.is_empty())
}

/// What the user picked or wrote for a question.
pub(super) fn values(answers: &Value, id: &str) -> Vec<String> {
    let given = answers[id]["answers"].as_array();
    let given = given.into_iter().flatten().filter_map(Value::as_str);
    let given = given.map(str::trim).filter(|text| !text.is_empty());
    given.map(str::to_string).collect()
}

impl<T> Answered<T> {
    /// Records that the provider got the answer, or that it did not.
    pub fn settle(&self, asker: Asker<'_>, sent: Result<(), String>) -> Result<(), String> {
        let Asker {
            state,
            thread_id,
            turn_id,
        } = asker;
        let kind = match self.kind {
            Kind::Approval(_) => "approval",
            Kind::Question => "userInput",
        };
        let request = Some(self.request_id.as_str());
        crate::provider_runtime::settle_response(state, thread_id, turn_id, kind, request, sent)?;
        let (tone, activity, summary, payload) = match (&self.kind, &self.answer) {
            (Kind::Approval(request_type), Answer::Decision(decision)) => (
                "approval",
                "approval.resolved",
                "Approval resolved",
                requests::approval_resolved(&self.request_id, request_type, decision),
            ),
            (_, Answer::Answers(answers)) => (
                "info",
                "user-input.resolved",
                "User input submitted",
                requests::user_input_resolved(&self.request_id, answers),
            ),
            (Kind::Question, Answer::Decision(_)) => return Ok(()),
        };
        emit_activity(state, thread_id, turn_id, tone, activity, summary, payload);
        Ok(())
    }
}
