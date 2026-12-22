//! Questions Codex asks in an answer without waiting (TypeScript `AsyncUserInput`): they are
//! part of the message, and their answers are an ordinary message, even after the turn.

use serde_json::{json, Value};

use crate::{rpc::orchestration::emit_domain_event, AppState};

/// TypeScript `PROVIDER_SEND_TURN_MAX_INPUT_CHARS`.
const MAX_INPUT_CHARS: usize = 500_000;

fn filled(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// The questions of a finished Codex message.
pub(crate) fn of_item(item: &Value) -> Option<Value> {
    let questions = item["questions"].as_array().filter(|all| !all.is_empty())?;
    let question = |question: &Value| {
        let mut kept = json!({ "title": filled(&question["title"])? });
        if !question["options"].is_null() {
            let options = question["options"]
                .as_array()
                .filter(|all| !all.is_empty())?;
            kept["options"] = options.iter().map(filled).collect::<Option<Value>>()?;
        }
        Some(kept)
    };
    questions.iter().map(question).collect()
}

/// Puts `questions` on a finished message of the thread. A subagent's stay plain text.
pub(crate) fn attach(state: &AppState, thread: &str, message: &str, questions: &Value) {
    let shown = state.db.as_ref().and_then(|db| {
        let db = db.lock().ok()?;
        if db.thread_parent(thread).ok()?.is_some() {
            return None;
        }
        let input = json!({ "questions": questions });
        db.set_async_questions(thread, message, &input).ok()?;
        let messages = db.list_thread_messages_json(thread).ok()?;
        messages.into_iter().find(|shown| shown["id"] == message)
    });
    let Some(mut shown) = shown else { return };
    if let Some(fields) = shown.as_object_mut() {
        fields.remove("id");
    }
    shown["threadId"] = json!(thread);
    shown["messageId"] = json!(message);
    emit_domain_event(state, "thread", thread, "thread.message-sent", None, shown);
}

/// What the user answered.
pub(crate) struct Answer {
    question: String,
    answers: Value,
    /// The message the provider and the conversation get.
    pub text: String,
}

impl Answer {
    /// Reads and checks the answer of a `thread.turn.start`.
    pub fn of(
        state: &AppState,
        thread: &str,
        provider: &str,
        command: &Value,
    ) -> Result<Option<Self>, String> {
        let response = &command["asyncUserInputResponse"];
        if response.is_null() {
            return Ok(None);
        }
        let messages = state.db.as_ref().and_then(|db| {
            let db = db.lock().ok()?;
            let is_child = db.thread_parent(thread).ok()?.is_some();
            let messages = db.list_thread_messages_json(thread).ok()?;
            (!is_child && provider == "codex").then_some(messages)
        });
        let messages = messages.unwrap_or_default();
        let question = messages.iter().find(|message| {
            message["id"] == response["messageId"]
                && message["role"] == "assistant"
                && !message["asyncUserInput"].is_null()
        });
        let question =
            question.ok_or("This asynchronous question is unavailable in this Codex thread.")?;
        let input = &question["asyncUserInput"];
        if !input["response"].is_null() {
            return Err(ALREADY_ANSWERED.into());
        }
        let empty = Vec::new();
        let questions = input["questions"].as_array().unwrap_or(&empty);
        let answers: Option<Vec<&str>> = response["answers"]
            .as_array()
            .and_then(|answers| answers.iter().map(filled).collect());
        let own = &command["message"]["messageId"];
        let answers = answers
            .filter(|answers| answers.len() == questions.len())
            .filter(|_| own.is_string() && !messages.iter().any(|message| message["id"] == *own))
            .ok_or("Provide one answer per question and a new response message id.")?;
        let text: Vec<String> = questions
            .iter()
            .zip(&answers)
            .map(|(question, answer)| {
                format!(
                    "{}\n{answer}",
                    question["title"].as_str().unwrap_or_default()
                )
            })
            .collect();
        let text = text.join("\n\n");
        if text.encode_utf16().count() > MAX_INPUT_CHARS {
            return Err("The question response exceeds the maximum message length.".into());
        }
        Ok(Some(Self {
            question: question["id"].as_str().unwrap_or_default().to_owned(),
            answers: json!(answers),
            text,
        }))
    }

    /// Saves the answer; only the first of several gets through.
    pub fn save(
        &self,
        state: &AppState,
        thread: &str,
        message: &str,
        command: Option<&str>,
    ) -> Result<(), String> {
        let response = json!({ "messageId": message, "answers": self.answers });
        let failed = |error: saint_sqlite::SqliteStoreError| error.to_string();
        let lock = || state.db.as_ref().and_then(|db| db.lock().ok());
        if let Some(db) = lock() {
            let first = db
                .answer_async_questions(thread, &self.question, &response)
                .map_err(failed)?;
            if !first {
                return Err(ALREADY_ANSWERED.into());
            }
        }
        let payload =
            json!({ "threadId": thread, "messageId": self.question, "response": response });
        let kind = "thread.async-user-input-answered";
        let sequence = emit_domain_event(state, "thread", thread, kind, command, payload);
        if let Some(db) = lock() {
            db.set_async_answer_sequence(thread, &self.question, sequence)
                .map_err(failed)?;
        }
        Ok(())
    }
}

const ALREADY_ANSWERED: &str = "This asynchronous question has already been answered.";
