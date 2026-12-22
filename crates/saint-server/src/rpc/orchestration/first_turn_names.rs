//! Names a model writes for a thread: its title and, in a worktree of its own, the branch
//! (TypeScript `maybeGenerateAndRenameThreadTitleForFirstTurn`,
//! `maybeGenerateAndRenameWorktreeBranchForFirstTurn` and `regenerateThreadTitle`).
use std::{path::Path, sync::Arc, time::Duration};

use serde_json::{json, Value};

use super::{
    apply_thread_meta_update, emit_domain_event, emit_shell_thread_upserted, goals, now_iso,
};
use crate::{
    agent_gateway::prompt_title_fallback,
    managed_worktrees::is_temporary_worktree_branch,
    rpc::{text_generation, text_prompts as prompts},
    rpc_ws::RpcError,
    AppState,
};

/// How long a branch waits for the thread creation that owns it to finish.
const CREATION_WAIT: Duration = Duration::from_secs(120);

/// The message that starts a turn.
pub(super) struct FirstMessage {
    pub id: String,
    pub text: String,
    pub attachments: Vec<Value>,
    pub model_selection: Value,
}

/// Names the thread in the background when `message` is the first one the user sent in it.
pub(super) fn spawn(state: &Arc<AppState>, thread_id: &str, message: FirstMessage) {
    // Tests ask for names themselves: the provider CLIs found here would be real ones.
    if cfg!(test) {
        return;
    }
    let (state, thread_id) = (state.clone(), thread_id.to_string());
    tokio::spawn(async move {
        let (title, branch) = tokio::join!(
            name_thread(&state, &thread_id, &message),
            name_branch(&state, &thread_id, &message),
        );
        for error in [title, branch].into_iter().filter_map(Result::err) {
            tracing::warn!(%thread_id, error = %error.message, "could not name a new thread");
        }
    });
}

fn thread(state: &AppState, thread_id: &str) -> Result<Value, RpcError> {
    let found = lock(state)?.get_thread_json(thread_id);
    found
        .map_err(|e| RpcError::new(e.to_string()))?
        .ok_or_else(|| RpcError::with_code(format!("Thread not found: {thread_id}"), "NOT_FOUND"))
}

fn messages(state: &AppState, thread_id: &str) -> Result<Vec<Value>, RpcError> {
    let found = lock(state)?.list_thread_messages_json(thread_id);
    found.map_err(|e| RpcError::new(e.to_string()))
}

fn lock(
    state: &AppState,
) -> Result<std::sync::MutexGuard<'_, saint_sqlite::SqliteStore>, RpcError> {
    let db = state.db.as_ref();
    db.ok_or_else(|| RpcError::new("Database unavailable"))?
        .lock()
        .map_err(|_| RpcError::new("Database lock poisoned"))
}

/// The thread, when `message` is the first the user wrote in it. Imported ones do not count.
fn first_turn(
    state: &AppState,
    thread_id: &str,
    message: &FirstMessage,
) -> Result<Option<Value>, RpcError> {
    let messages = messages(state, thread_id)?;
    let first = messages.iter().find(|message| {
        message["role"] == "user"
            && matches!(
                message["source"].as_str(),
                Some("native" | "async-user-input")
            )
    });
    if first.map_or(true, |first| first["id"] != message.id.as_str()) {
        return Ok(None);
    }
    thread(state, thread_id).map(Some)
}

/// Gives the thread `title` unless it was renamed since it was `expected`.
fn rename(
    state: &AppState,
    thread_id: &str,
    expected: &str,
    title: &str,
) -> Result<bool, RpcError> {
    {
        let db = lock(state)?;
        let failed = |e: saint_sqlite::SqliteStoreError| RpcError::new(e.to_string());
        let current = db.get_thread_json(thread_id).map_err(failed)?;
        let same = current.is_some_and(|thread| thread["title"] == expected);
        if !same
            || !db
                .update_thread_title_if_live(thread_id, title)
                .map_err(failed)?
        {
            return Ok(false);
        }
    }
    let changed = json!({ "threadId": thread_id, "title": title, "updatedAt": now_iso() });
    let seq = emit_domain_event(
        state,
        "thread",
        thread_id,
        "thread.meta-updated",
        None,
        changed,
    );
    emit_shell_thread_upserted(state, thread_id, seq);
    Ok(true)
}

/// A name is a few words: the thread's own effort would only cost time.
fn quick(mut selection: Value) -> Value {
    if selection["options"]["effort"].is_string() {
        selection["options"]["effort"] = json!("low");
    }
    selection
}

async fn write(
    state: &AppState,
    selection: Value,
    field: &str,
    prompt: &str,
) -> Result<String, RpcError> {
    let payload = json!({ "textGenerationModelSelection": quick(selection) });
    let made = text_generation::write(state, &payload, field, prompt).await?;
    Ok(made[field].as_str().unwrap_or_default().to_string())
}

async fn name_thread(
    state: &AppState,
    thread_id: &str,
    message: &FirstMessage,
) -> Result<(), RpcError> {
    let Some(thread) = first_turn(state, thread_id, message)? else {
        return Ok(());
    };
    let subject = goals::subject(&message.id, &message.text);
    let seed = match subject.trim() {
        "" => {
            let file = message.attachments.first();
            let named = file.and_then(|file| file["name"].as_str().or(file["text"].as_str()));
            named.unwrap_or_default()
        }
        subject => subject,
    };
    let fallback = prompt_title_fallback(seed);
    let mut current = thread["title"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_string();
    let generic = current.is_empty() || current == prompt_title_fallback("");
    if !generic && current != fallback {
        return Ok(());
    }
    // The words of the message stand in until the model answers, or when it cannot.
    if generic && fallback != current && rename(state, thread_id, &current, &fallback)? {
        current = fallback;
    }
    let writer = text_generation::writer(state, &message.model_selection);
    let prompt = prompts::thread_title(subject, &message.attachments);
    let answer = write(state, writer, "title", &prompt).await?;
    if let Some(title) = prompts::clean_title(&answer).filter(|title| *title != current) {
        rename(state, thread_id, &current, &title)?;
    }
    Ok(())
}

/// Waits until the thread creation that owns the worktree is done: it checks the branch it
/// made. `false` when the creation failed or is unknown.
async fn creation_finished(state: &AppState, operation: &str) -> Result<bool, RpcError> {
    let deadline = tokio::time::Instant::now() + CREATION_WAIT;
    loop {
        let row = lock(state)?.gateway_operation_by_id(operation);
        let row = row.map_err(|e| RpcError::new(e.to_string()))?;
        match row.as_ref().map(|row| row.status.as_str()) {
            Some("completed") => return Ok(true),
            Some("reserved" | "dispatching") if tokio::time::Instant::now() < deadline => {}
            _ => return Ok(false),
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn name_branch(
    state: &AppState,
    thread_id: &str,
    message: &FirstMessage,
) -> Result<(), RpcError> {
    let Some(thread) = first_turn(state, thread_id, message)? else {
        return Ok(());
    };
    let (Some(branch), Some(folder)) = (thread["branch"].as_str(), thread["worktreePath"].as_str())
    else {
        return Ok(());
    };
    if !is_temporary_worktree_branch(branch) {
        return Ok(());
    }
    // A branch is Git writing, like a commit: the model chosen in the settings names it.
    let writer = text_generation::writer(state, &Value::Null);
    let subject = goals::subject(&message.id, &message.text);
    let prompt = prompts::branch_name(subject, &message.attachments);
    let wanted = prompts::clean_branch(&write(state, writer, "branch", &prompt).await?);
    if let Some(operation) = thread["gatewayOperationId"].as_str() {
        if !creation_finished(state, operation).await? {
            return Ok(());
        }
    }
    let environment = state.gitlab_auth.child_env_for_scope(None).await;
    let (path, old) = (folder.to_string(), branch.to_string());
    let renamed = tokio::task::spawn_blocking(move || {
        saint_git::git_rename_worktree_branch(Path::new(&path), &old, &wanted, &environment)
    })
    .await
    .map_err(|e| RpcError::new(e.to_string()))?
    .map_err(|e| RpcError::new(e.to_string()))?;
    let Some(name) = renamed else {
        return Ok(());
    };
    let update = json!({
        "threadId": thread_id,
        "branch": name,
        "worktreePath": folder,
        "associatedWorktreePath": folder,
        "associatedWorktreeBranch": name,
        "associatedWorktreeRef": name,
    });
    apply_thread_meta_update(state, &update, None, &now_iso()).map(|_| ())
}

/// `orchestration.regenerateThreadTitle`.
pub(super) async fn regenerate(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let thread_id = payload["threadId"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default();
    if thread_id.is_empty() {
        return Err(RpcError::with_code("threadId is required", "INVALID_INPUT"));
    }
    let thread = thread(state, thread_id)?;
    if !thread["archivedAt"].is_null() || !thread["deletedAt"].is_null() {
        return Err(RpcError::new("Thread is unavailable."));
    }
    let Some(context) = prompts::conversation(&messages(state, thread_id)?) else {
        return Ok(json!({ "status": "no-context", "title": Value::Null }));
    };
    let current = thread["title"].as_str().unwrap_or_default();
    let writer = text_generation::writer(state, &thread["modelSelection"]);
    let answer = write(
        state,
        writer,
        "title",
        &prompts::conversation_title(&context),
    )
    .await?;
    let title = prompts::clean_title(&answer)
        .ok_or_else(|| RpcError::new("The generated thread title was empty or generic."))?;
    if title == current {
        return Ok(json!({ "status": "unchanged", "title": current }));
    }
    Ok(match rename(state, thread_id, current, &title)? {
        true => json!({ "status": "renamed", "title": title }),
        false => json!({ "status": "stale", "title": Value::Null }),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn state(dir: &Path) -> AppState {
        let mut state = AppState::with_db(None, None);
        Arc::make_mut(&mut state.config).state_dir = dir.join("state");
        state
    }

    fn add_thread(state: &AppState, id: &str, title: &str, text: &str) -> FirstMessage {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        let now = now_iso();
        let model = r#"{"provider":"antigravity","model":"x"}"#;
        let _ = db.upsert_project(
            "p-1", "project", "Demo", "/tmp", None, "[]", false, None, &now, &now,
        );
        db.upsert_thread(
            id,
            "p-1",
            title,
            model,
            "full-access",
            "default",
            None,
            None,
            "local",
            &now,
            &now,
        )
        .unwrap();
        let message = format!("{id}-m");
        db.insert_thread_message(id, &message, None, "user", text, false, &now)
            .unwrap();
        FirstMessage {
            id: message,
            text: text.to_string(),
            attachments: Vec::new(),
            model_selection: serde_json::from_str(model).unwrap(),
        }
    }

    fn title(state: &AppState, id: &str) -> String {
        thread(state, id).unwrap()["title"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn a_model_names_new_threads_but_not_ones_the_user_named() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let answer = text_generation::tests::fake_writer(&state, dir.path());
        let text = "please fix the login page that breaks on phones";
        std::fs::write(&answer, r#"{"title":"\"Fix phone login page.\""}"#).unwrap();

        for (id, before, after) in [
            ("t-new", "New thread", "Fix phone login page"),
            (
                "t-words",
                "please fix the login page that",
                "Fix phone login page",
            ),
            ("t-own", "My own name", "My own name"),
        ] {
            let message = add_thread(&state, id, before, text);
            name_thread(&state, id, &message).await.unwrap();
            assert_eq!(title(&state, id), after);
        }

        let mut later = add_thread(&state, "t-later", "New thread", text);
        later.id = "second message".into();
        name_thread(&state, "t-later", &later).await.unwrap();
        assert_eq!(title(&state, "t-later"), "New thread");

        // Without an answer the words of the message stay.
        std::fs::write(&answer, "no").unwrap();
        let message = add_thread(&state, "t-off", "New thread", text);
        assert!(name_thread(&state, "t-off", &message).await.is_err());
        assert_eq!(title(&state, "t-off"), "please fix the login page that");
        assert!(!rename(&state, "t-off", "New thread", "Late").unwrap());
    }

    #[tokio::test]
    async fn a_title_is_written_again_from_the_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let answer = text_generation::tests::fake_writer(&state, dir.path());
        std::fs::write(&answer, r#"{"title":"Session"}"#).unwrap();
        add_thread(&state, "t", "Old", "fix it");
        let ask = json!({ "threadId": "t" });
        assert!(regenerate(&state, &ask).await.is_err());
        std::fs::write(&answer, r#"{"title":"Fix it"}"#).unwrap();
        let done = regenerate(&state, &ask).await.unwrap();
        assert_eq!(done, json!({ "status": "renamed", "title": "Fix it" }));
        let done = regenerate(&state, &ask).await.unwrap();
        assert_eq!(done["status"], "unchanged");
        assert_eq!(title(&state, "t"), "Fix it");
        add_thread(&state, "quiet", "Old", " ");
        let done = regenerate(&state, &json!({ "threadId": "quiet" }))
            .await
            .unwrap();
        assert_eq!(done["status"], "no-context");
    }

    #[tokio::test]
    async fn a_worktree_branch_gets_a_name_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let answer = text_generation::tests::fake_writer(&state, dir.path());
        std::fs::write(&answer, r#"{"branch":"Fix Login!"}"#).unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| saint_git::run_git_with_env(&repo, args, None).unwrap();
        git(&["init", "-b", "saint/0123abcd"]);
        git(&[
            "-c",
            "user.name=a",
            "-c",
            "user.email=a@b",
            "commit",
            "--allow-empty",
            "-m",
            "x",
        ]);
        git(&["branch", "saint/fix-login"]);
        let message = add_thread(&state, "t", "T", "fix the login");
        let folder = repo.to_str().unwrap();
        let place = |branch: &str| {
            let update = json!({ "threadId": "t", "branch": branch, "worktreePath": folder });
            apply_thread_meta_update(&state, &update, None, &now_iso()).unwrap();
        };
        place("saint/0123abcd");
        name_branch(&state, "t", &message).await.unwrap();
        assert_eq!(
            git(&["branch", "--show-current"]).trim(),
            "saint/fix-login-1"
        );
        let named = thread(&state, "t").unwrap();
        assert_eq!(named["branch"], "saint/fix-login-1");
        assert_eq!(named["associatedWorktreeBranch"], "saint/fix-login-1");
        // A branch with a name keeps it.
        std::fs::write(&answer, r#"{"branch":"other"}"#).unwrap();
        name_branch(&state, "t", &message).await.unwrap();
        assert_eq!(
            git(&["branch", "--show-current"]).trim(),
            "saint/fix-login-1"
        );
    }
}
