//! What the user will likely write next in a chat (`server.generatePromptSuggestion`). Written by
//! the provider of the chat itself, so nothing of it reaches another service, and for all of them.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::{json, Value};

use super::{
    orchestration::{effort_router, emit_activity, opencode},
    server_and_provider::load_settings,
    text_generation::{selected_profile, write_priced},
    text_prompts as prompts,
};
use crate::{rpc_ws::RpcError, AppState};

/// Longer than what a composer shows in a line or two.
const MAX_CHARS: usize = 160;
const RETRY_WITHIN: Duration = Duration::from_secs(30);

/// The cheapest model of a provider with a fixed choice, by the public prices of December 2026.
/// Gemini Hydrogen costs the same as Helium, which every Antigravity plan has too.
fn cheapest(provider: &str) -> Option<&'static str> {
    match provider {
        "claudeAgent" => Some("haiku"),
        "codex" => Some("gpt-6-luna"),
        "antigravity" => Some("Gemini Helium"),
        _ => None,
    }
}

/// Asks `model` on the chat's own account, with the effort "auto" chooses for so short a task.
fn writer(settings: &Value, selection: &Value, model: &str) -> Value {
    let (provider, instance) = selected_profile(settings, selection);
    let effort = effort_router::route(provider, model, "Suggest my next message.", false);
    json!({
        "provider": provider,
        "instanceId": instance,
        "model": model,
        "options": { "effort": effort.unwrap_or("auto") },
    })
}

/// The models to ask, in order: the cheapest, then the chat's own, because a plan or a gateway
/// may not have the cheapest.
async fn models(state: &Arc<AppState>, settings: &Value, selection: &Value) -> Vec<String> {
    let own = selection["model"].as_str().unwrap_or_default();
    let (provider, instance) = selected_profile(settings, selection);
    let mut models: Vec<String> = cheapest(provider).map(str::to_owned).into_iter().collect();
    if provider == "opencode" {
        let offered = opencode::offers(state, instance, &state.config.home_dir, false).await;
        let offered = offered.map(|(offered, _)| offered).unwrap_or_default();
        models.extend(offered["cheapest"][own].as_str().map(str::to_owned));
    }
    if !models.iter().any(|model| model == own) {
        models.push(own.to_owned());
    }
    models
}

/// One line without the quotes some models add, or `None` when it is no message.
fn clean(answer: &str) -> Option<String> {
    let text = answer.split_whitespace().collect::<Vec<_>>().join(" ");
    let quotes = [('"', '"'), ('“', '”'), ('`', '`')];
    let bare = quotes
        .iter()
        .find_map(|(open, close)| text.strip_prefix(*open)?.strip_suffix(*close));
    let text = bare.unwrap_or(&text).trim();
    let fits = !text.is_empty() && text.chars().count() <= MAX_CHARS;
    fits.then(|| text.to_owned())
}

pub(crate) async fn generate(state: &Arc<AppState>, payload: &Value) -> Result<Value, RpcError> {
    let none = || Ok(json!({ "suggestion": Value::Null }));
    let started = Instant::now();
    let thread_id = payload["threadId"].as_str().unwrap_or_default().trim();
    if thread_id.is_empty() {
        return Err(RpcError::with_code("threadId is required", "INVALID_INPUT"));
    }
    if state.turn_runtime.is_occupied(thread_id) {
        return none();
    }
    let (thread, root, messages) = {
        let db = state.db.as_ref();
        let db = db.ok_or_else(|| RpcError::new("Database unavailable"))?;
        let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let failed = |error: saint_sqlite::SqliteStoreError| RpcError::new(error.to_string());
        let thread = db.get_thread_shell_json(thread_id).map_err(failed)?;
        let thread = thread.filter(|thread| thread["archivedAt"].is_null());
        let thread =
            thread.ok_or_else(|| RpcError::with_code("Thread is unavailable.", "NOT_FOUND"))?;
        let project = thread["projectId"].as_str().unwrap_or_default();
        let project = db.get_project_json(project).map_err(failed)?;
        let root = project.and_then(|project| Some(project["workspaceRoot"].as_str()?.to_owned()));
        (thread, root, db.list_thread_messages_json(thread_id).map_err(failed)?)
    };
    // In a lesson the likely next message is the answer the learner should find.
    if crate::learning::is_lesson(&state.config.chat_workspace_root, root.as_deref()) {
        return none();
    }
    let answered = messages.last().is_some_and(|last| last["role"] == "assistant");
    let Some(conversation) = prompts::conversation(&messages).filter(|_| answered) else {
        return none();
    };
    let (settings, selection) = (load_settings(state), &thread["modelSelection"]);
    let prompt = prompts::suggestion(&conversation);
    let mut failure = RpcError::new("Missing text generation model.");
    for model in models(state, &settings, selection).await {
        let writer = writer(&settings, selection, &model);
        let asked = json!({ "textGenerationModelSelection": writer });
        let mut cost = None;
        let made = write_priced(state, &asked, "suggestion", &prompt, &mut cost).await;
        let turn = thread["latestTurn"]["turnId"].as_str();
        if let (Some(turn), Some(cost)) = (turn, cost.filter(|cost| *cost > 0.0)) {
            let payload = json!({ "totalCostUsd": cost });
            let (kind, summary) = ("turn.suggestion-cost", "Suggestion cost");
            emit_activity(state, thread_id, turn, "info", kind, summary, payload);
        }
        match made {
            Ok(made) => {
                let suggestion = clean(made["suggestion"].as_str().unwrap_or_default());
                return Ok(json!({ "suggestion": suggestion }));
            }
            Err(error) => failure = error,
        }
        // After a slow failure a suggestion would come too late, and the tokens may be spent.
        if started.elapsed() > RETRY_WITHIN {
            break;
        }
    }
    Err(failure)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::rpc::orchestration::claude_live::tests::{provider_fixture, Fixture, THREAD};

    /// Answers as each CLI does: a file for Codex, `structured_output` for the others.
    const FAKE_CLI: &str = r#"#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
here = os.path.dirname(os.path.abspath(__file__))
if "clean" in args:
    open(os.path.join(here, "cleaned"), "w").write(args[-1]); sys.exit(0)
asked = args[args.index("-p") + 1] if "--print-timeout" in args else sys.stdin.read()
json.dump({"args": args, "asked": asked}, open(os.path.join(here, "asked"), "w"))
if os.path.exists(os.path.join(here, "refuses")) and open(os.path.join(here, "refuses")).read() in args:
    sys.exit(1)
answer = json.load(open(os.path.join(here, "answer")))
if "--output-last-message" in args:
    json.dump(answer, open(args[args.index("--output-last-message") + 1], "w"))
else:
    print(json.dumps({"is_error": False, "status": "SUCCESS", "conversation_id": "c-1", "structured_output": answer, "total_cost_usd": 0.0021}))
"#;

    fn chat(provider: &str, model: &str) -> Fixture {
        let f = provider_fixture(provider, model, FAKE_CLI, "full-access");
        std::fs::write(f.root.join("auth.json"), r#"{"OPENAI_API_KEY":"k"}"#).unwrap();
        let mut settings = load_settings(&f.state);
        settings["providers"][provider]["homePath"] = json!(f.root);
        *f.state.settings_cache.write().unwrap() = Some(settings);
        say(&f, "user", "Sửa lỗi đăng nhập");
        say(&f, "assistant", "Đã sửa. Chưa chạy test.");
        f
    }

    fn say(f: &Fixture, role: &str, text: &str) {
        let (id, now) = (uuid::Uuid::new_v4().to_string(), "2026-12-25T00:00:00.000Z");
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.upsert_thread_message_full(
            THREAD, &id, None, role, text, false, None, None, None, "native", None, None, now, now,
        )
        .unwrap();
    }

    async fn suggest(f: &Fixture, answer: &str) -> Value {
        let answer = json!({ "suggestion": answer }).to_string();
        std::fs::write(f.root.join("answer"), answer).unwrap();
        generate(&f.state, &json!({ "threadId": THREAD })).await.unwrap()["suggestion"].take()
    }

    #[tokio::test]
    async fn the_provider_of_the_chat_suggests() {
        for (provider, model, cheapest) in [
            ("claudeAgent", "claude-sonnet-5-6", "haiku"),
            ("codex", "gpt-5.5", "gpt-6-luna"),
            ("antigravity", "gemini-4-hydrogen-high", "Gemini Helium (Low)"),
        ] {
            let f = chat(provider, model);
            assert_eq!(suggest(&f, " \"Chạy test\ngiúp mình\" ").await, "Chạy test giúp mình");
            let asked = std::fs::read_to_string(f.root.join("asked")).unwrap();
            let asked: Value = serde_json::from_str(&asked).unwrap();
            let args = asked["args"].as_array().unwrap();
            assert!(args.contains(&json!(cheapest)), "{args:?}");
            let question = asked["asked"].as_str().unwrap();
            assert!(question.contains("User: Sửa lỗi đăng nhập"), "{provider}");
            assert_eq!(suggest(&f, "").await, Value::Null, "{provider}");
            // Antigravity saves every question as a conversation.
            assert_eq!(f.root.join("cleaned").exists(), provider == "antigravity");
        }
    }

    #[tokio::test]
    async fn the_turn_records_what_its_suggestion_cost() {
        let f = chat("claudeAgent", "claude-sonnet-5-6");
        {
            let db = f.state.db.as_ref().unwrap().lock().unwrap();
            assert!(db.begin_subagent_turn(THREAD, "turn", "2026-12-25T00:00:00.000Z").unwrap());
        }
        suggest(&f, "Run the tests").await;
        assert_eq!(f.payloads("turn.suggestion-cost"), [json!({ "totalCostUsd": 0.0021 })]);
    }

    #[tokio::test]
    async fn the_model_of_the_chat_stands_in_for_a_missing_one() {
        let f = chat("claudeAgent", "claude-sonnet-5-6");
        std::fs::write(f.root.join("refuses"), "haiku").unwrap();
        assert_eq!(suggest(&f, "Run the tests").await, "Run the tests");
        let asked = std::fs::read_to_string(f.root.join("asked")).unwrap();
        assert!(asked.contains("claude-sonnet-5-6"), "{asked}");
    }

    #[tokio::test]
    async fn nothing_is_suggested_before_an_answer_or_during_a_turn() {
        let f = chat("claudeAgent", "claude-sonnet-5-6");
        assert!(f.state.turn_runtime.occupy(THREAD, "turn"));
        assert_eq!(suggest(&f, "x").await, Value::Null);
        f.state.turn_runtime.release(THREAD, "turn");
        say(&f, "user", "wait");
        assert_eq!(suggest(&f, "x").await, Value::Null);
        assert!(!f.root.join("asked").exists());
        assert!(generate(&f.state, &json!({ "threadId": "gone" })).await.is_err());
    }

    #[tokio::test]
    async fn a_lesson_gets_no_suggestion() {
        let f = chat("claudeAgent", "claude-sonnet-5-6");
        let folder = f.state.config.chat_workspace_root.join("Learning");
        {
            let db = f.state.db.as_ref().unwrap().lock().unwrap();
            let project = db.get_thread_shell_json(THREAD).unwrap().unwrap()["projectId"].take();
            let project = project.as_str().unwrap();
            let (root, now) = (folder.to_str().unwrap(), "2026-12-25T00:00:00.000Z");
            db.upsert_project(project, "project", "Learning", root, None, "[]", false, None, now, now)
                .unwrap();
        }
        assert_eq!(suggest(&f, "Because it calls itself").await, Value::Null);
        assert!(!f.root.join("asked").exists());
    }

    #[test]
    fn a_suggestion_is_a_short_line() {
        assert_eq!(clean("“Run the tests”").as_deref(), Some("Run the tests"));
        assert_eq!(clean("Use `x`").as_deref(), Some("Use `x`"));
        assert_eq!(clean(&"x".repeat(161)), None);
    }

    #[test]
    fn the_account_of_the_chat_is_asked_with_auto_effort() {
        let own = json!({ "provider": "codex", "instanceId": "codex_2", "model": "large" });
        let expected = json!({
            "provider": "codex", "instanceId": "codex_2", "model": "small",
            "options": { "effort": "low" },
        });
        assert_eq!(writer(&json!({}), &own, "small"), expected);
        let own = json!({ "provider": "opencode", "model": "p/m" });
        assert_eq!(writer(&json!({}), &own, "p/m")["options"]["effort"], "auto");
    }
}
