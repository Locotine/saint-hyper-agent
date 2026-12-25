//! What the user will likely write next in a chat (`server.generatePromptSuggestion`). Written by
//! the provider of the chat itself, so nothing of it reaches another service, and for all of them.

use serde_json::{json, Value};

use super::{
    server_and_provider::load_settings,
    text_generation::{selected_profile, write},
    text_prompts as prompts,
};
use crate::{rpc_ws::RpcError, AppState};

/// Longer than what a composer shows in a line or two.
const MAX_CHARS: usize = 160;

/// The model for the texts of the settings when it is of the chat's own account, else the chat's
/// model with little effort.
fn writer(settings: &Value, selection: &Value) -> Value {
    let chosen = &settings["textGenerationModelSelection"];
    let (provider, instance) = selected_profile(settings, selection);
    if chosen["model"].is_string() && selected_profile(settings, chosen) == (provider, instance) {
        return chosen.clone();
    }
    json!({
        "provider": provider,
        "instanceId": instance,
        "model": selection["model"],
        "options": { "effort": "low" },
    })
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

pub(crate) async fn generate(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let none = || Ok(json!({ "suggestion": Value::Null }));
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
    let writer = writer(&load_settings(state), &thread["modelSelection"]);
    let asked = json!({ "textGenerationModelSelection": writer });
    let made = write(state, &asked, "suggestion", &prompts::suggestion(&conversation)).await?;
    let suggestion = clean(made["suggestion"].as_str().unwrap_or_default());
    Ok(json!({ "suggestion": suggestion }))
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
answer = json.load(open(os.path.join(here, "answer")))
if "--output-last-message" in args:
    json.dump(answer, open(args[args.index("--output-last-message") + 1], "w"))
else:
    print(json.dumps({"is_error": False, "status": "SUCCESS", "conversation_id": "c-1", "structured_output": answer}))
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
        for (provider, model) in [
            ("claudeAgent", "claude-sonnet-5-6"),
            ("codex", "gpt-5.5"),
            ("antigravity", "gemini-helium-high"),
        ] {
            let f = chat(provider, model);
            assert_eq!(suggest(&f, " \"Chạy test\ngiúp mình\" ").await, "Chạy test giúp mình");
            let asked = std::fs::read_to_string(f.root.join("asked")).unwrap();
            let asked: Value = serde_json::from_str(&asked).unwrap();
            let args = asked["args"].as_array().unwrap();
            assert!(args.contains(&json!(model)) || provider == "codex", "{args:?}");
            let question = asked["asked"].as_str().unwrap();
            assert!(question.contains("User: Sửa lỗi đăng nhập"), "{provider}");
            assert_eq!(suggest(&f, "").await, Value::Null, "{provider}");
            // Antigravity saves every question as a conversation.
            assert_eq!(f.root.join("cleaned").exists(), provider == "antigravity");
        }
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
        let settings = json!({ "textGenerationModelSelection": { "provider": "codex", "model": "small" } });
        let own = json!({ "provider": "codex", "instanceId": "codex", "model": "large" });
        assert_eq!(writer(&settings, &own)["model"], "small");
        let other = json!({ "provider": "codex", "instanceId": "codex_2", "model": "large" });
        assert_eq!(writer(&settings, &other)["model"], "large");
        let claude = json!({ "provider": "claudeAgent", "model": "large" });
        assert_eq!(writer(&settings, &claude)["provider"], "claudeAgent");
    }
}
