//! Summarizes a large conversation once it has rested a while, so that the next message neither
//! waits for that nor sends the whole history again. Off unless the user turns
//! `idleCompactionEnabled` on.
//!
//! It is no turn: nothing shows as running and no "finished" notice follows. The thread is held
//! meanwhile, so a message sent to it queues, and stops the compaction to go ahead at once.

use std::{collections::HashMap, future::Future, path::Path, sync::Arc, time::Duration};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

use super::{
    acp, claude_compaction, claude_live::ClaudeOptions, load_claude_state, load_persisted_resume_id,
    load_settings, resolve_antigravity_cli_model_label, resolve_configured_binary,
    start_queued_turn_execution,
};
use crate::{
    provider_accounts, provider_runtime::build_spawn_command, rpc::project_import, AppState,
};

const LOOK_EVERY: Duration = Duration::from_secs(60);
const RESTED_MINUTES: i64 = 15;
/// A thread left longer than this is not touched, such as the ones found when the server starts.
const LEFT_MINUTES: i64 = 60;
/// Below this share of the window a summary loses more than it saves.
const FULL_SHARE: f64 = 0.5;
const LARGE_TOKENS: f64 = 200_000.0;
const MESSAGE_POLL: Duration = Duration::from_millis(200);
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

pub fn spawn(state: AppState) {
    let state = Arc::new(state);
    tokio::spawn(async move {
        let mut tried = HashMap::new();
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            sweep(&state, Utc::now(), &mut tried).await;
        }
    });
}

/// Compacts, one after another, the threads that rest now. `tried` holds the end of the turn
/// after which each was tried, because one attempt per rest is enough.
async fn sweep(state: &Arc<AppState>, now: DateTime<Utc>, tried: &mut HashMap<String, String>) {
    if load_settings(state)["idleCompactionEnabled"] != true {
        return;
    }
    let at = |minutes| {
        let at = now - chrono::Duration::minutes(minutes);
        at.to_rfc3339_opts(SecondsFormat::Millis, true)
    };
    let resting = state.db.as_ref().and_then(|db| {
        let db = db.lock().ok()?;
        db.threads_resting_between(&at(LEFT_MINUTES), &at(RESTED_MINUTES)).ok()
    });
    let resting = resting.unwrap_or_default();
    tried.retain(|thread, _| resting.iter().any(|(id, _)| id == thread));
    for (thread, ended) in resting {
        if tried.get(&thread) == Some(&ended) || !is_due(state, &thread) {
            continue;
        }
        tried.insert(thread.clone(), ended);
        if let Err(reason) = compact(state, &thread).await {
            tracing::warn!(thread_id = %thread, reason, "Could not compact an idle conversation");
        }
    }
}

/// Whether nothing waits in the thread and its conversation is worth a summary.
fn is_due(state: &AppState, thread_id: &str) -> bool {
    let runtime = &state.turn_runtime;
    if runtime.is_occupied(thread_id) || runtime.works_in_background(thread_id) {
        return false;
    }
    let read = state.db.as_ref().and_then(|db| {
        let db = db.lock().ok()?;
        let thread = db.get_thread_shell_json(thread_id).ok()??;
        Some((thread, db.list_recent_context_activities(thread_id, 1).ok()?))
    });
    let Some((thread, activities)) = read else {
        return false;
    };
    let waits = ["hasPendingApprovals", "hasPendingUserInput", "hasActionableProposedPlan"];
    let absent = [
        "archivedAt",
        "settledAt",
        "sidechatExpiredAt",
        // The conversation of a subagent belongs to its parent.
        "parentThreadId",
        "claudeCacheReview",
    ];
    let status = thread["session"]["status"].as_str().unwrap_or_default();
    waits.iter().all(|key| thread[*key] != true)
        && absent.iter().all(|key| thread[*key].is_null())
        && thread["latestTurn"]["state"] == "completed"
        && !matches!(status, "running" | "starting" | "connecting" | "error")
        // After a compaction nothing says how full the window is.
        && activities.first().is_some_and(|(kind, _, usage)| {
            kind == "context-window.updated" && is_large(usage)
        })
}

fn is_large(usage: &Value) -> bool {
    let count = |key: &str| usage[key].as_f64().filter(|count| *count > 0.0);
    let limit = count("autoCompactThreshold").or(count("maxTokens"));
    let used = count("usedTokens").or_else(|| Some(count("usedPercent")? / 100.0 * limit?));
    used.is_some_and(|used| {
        used >= LARGE_TOKENS || limit.is_some_and(|limit| used >= FULL_SHARE * limit)
    })
}

/// Holds the thread, also when what happens meanwhile panics.
struct Held(Arc<AppState>, String, String);

impl Held {
    fn take(state: &Arc<AppState>, thread_id: &str) -> Option<Self> {
        let turn_id = Uuid::new_v4().to_string();
        let free = state.turn_runtime.occupy(thread_id, &turn_id);
        free.then(|| Self(state.clone(), thread_id.to_string(), turn_id))
    }

    /// Lets go of the thread, or starts what was sent to it meanwhile.
    async fn end(self) {
        let next = self.0.turn_runtime.next_turn(&self.1, &self.2).await;
        if let Some(next) = next {
            start_queued_turn_execution(self.0.clone(), &self.1, next);
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.turn_runtime.release(&self.1, &self.2);
    }
}

/// Ends when a message waits for the thread, or the thread is gone.
async fn wanted(state: &AppState, thread_id: &str) {
    loop {
        tokio::time::sleep(MESSAGE_POLL).await;
        let kept = state.db.as_ref().and_then(|db| {
            let thread = db.lock().ok()?.get_thread_shell_json(thread_id).ok()??;
            thread["archivedAt"].is_null().then_some(())
        });
        if kept.is_none() || state.turn_runtime.has_queued_turns(thread_id).await {
            return;
        }
    }
}

/// `provider.compactThread`: the user asked for it, so messages sent meanwhile wait.
pub(crate) async fn by_hand(
    state: &Arc<AppState>,
    thread_id: &str,
) -> Result<Value, crate::rpc::RpcError> {
    // Checks the thread first, as it also refuses one that is busy.
    let held = Held::take(state, thread_id);
    let done = project_import::compact_thread(state, thread_id, held.is_some()).await;
    if let Some(held) = held {
        held.end().await;
    }
    done
}

pub(super) async fn compact(state: &Arc<AppState>, thread_id: &str) -> Result<(), String> {
    let Some(held) = Held::take(state, thread_id) else {
        return Ok(());
    };
    let stop = async {
        tokio::select! {
            () = wanted(state, thread_id) => {}
            () = tokio::time::sleep(super::opencode::COMPACT_LIMIT) => {}
        }
    };
    let done = run(state, thread_id, stop).await;
    held.end().await;
    done
}

async fn run(
    state: &Arc<AppState>,
    thread_id: &str,
    until: impl Future<Output = ()>,
) -> Result<(), String> {
    let (thread, cwd) =
        crate::pr_auto_fix::resolve_thread_cwd(state, thread_id).map_err(|e| e.message)?;
    let selection = &thread["modelSelection"];
    let settings = load_settings(state);
    let (provider, instance) =
        crate::rpc::text_generation::selected_profile(&settings, selection);
    // `None` also when the last turn ran on another provider than the next one will.
    let session = load_persisted_resume_id(state, thread_id, provider)
        .ok_or("the provider has no saved conversation")?;
    if matches!(provider, "codex" | "opencode") {
        return project_import::compact_idle(state, thread_id, until)
            .await
            .map_err(|error| error.message);
    }
    let (binary, _) = resolve_configured_binary(state, provider, instance)
        .ok_or_else(|| format!("the CLI of {provider} is not installed"))?;
    let environment = provider_accounts::environment(&state.config, &settings, instance);
    let mut command = build_spawn_command(&binary);
    command
        .env_remove("CLAUDECODE")
        .envs(environment.iter().map(|(name, value)| (name, value)))
        .current_dir(Path::new(&cwd));
    let model = selection["model"].as_str();
    match provider {
        "claudeAgent" => {
            let options = ClaudeOptions::new(
                model,
                None,
                selection["options"].as_object(),
                thread["runtimeMode"].as_str().unwrap_or("full-access"),
                "default",
            );
            let account = provider_accounts::claude_config_dir(&state.config, &settings, instance);
            crate::provider_runtime::apply_claude_process_env(
                &mut command,
                &state.config.home_dir,
                account.as_deref(),
                &environment,
                false,
            );
            command
                .args(["-p", "/compact", "--resume", &session])
                .args(["--output-format", "stream-json", "--verbose"])
                .args(["--tools", "", "--strict-mcp-config", "--permission-mode", "dontAsk"])
                .args(["--settings", r#"{"disableAllHooks":true}"#]);
            if let Some(model) = &options.model {
                command.args(["--model", model]);
            }
            // The process that rests with the thread still knows the whole conversation.
            state.claude_processes.retire_and_wait(thread_id).await;
            let output = print(command, until).await?;
            let Some(output) = output else { return Ok(()) };
            let (_, left) = claude_compaction::confirmed(&output, &session)
                .ok_or("Claude did not confirm the compaction")?;
            remember_size(state, thread_id, left);
        }
        "antigravity" => {
            command.envs(acp::OWN_ENV).args(["--conversation", &session]);
            command.args(["--print-timeout", "0s"]);
            if let Some(model) = model.filter(|m| !matches!(*m, "" | "default" | "auto")) {
                command.args(["--model", &resolve_antigravity_cli_model_label(model, None)]);
            }
            command.args(["--output-format", "stream-json", "-p", "/compact"]);
            let output = print(command, until).await?;
            let Some(output) = output else { return Ok(()) };
            if !antigravity_compacted(&output, &session) {
                return Err("Antigravity did not confirm the compaction".into());
            }
        }
        _ => return Err(format!("{provider} cannot compact")),
    }
    project_import::show_compaction(state, thread_id);
    Ok(())
}

/// What the CLI printed. `None` when it was stopped early, which leaves the conversation as it
/// was: both write the summary once they have it.
async fn print(
    command: tokio::process::Command,
    until: impl Future<Output = ()>,
) -> Result<Option<String>, String> {
    let finished = crate::bounded_command::run(command, until, MAX_OUTPUT_BYTES)
        .await
        .map_err(|error| error.to_string())?;
    Ok((!finished.stopped).then_some(finished.stdout))
}

/// Whether the conversation got a checkpoint, which holds the summary. A `/compact` that did
/// nothing also ends in success.
fn antigravity_compacted(output: &str, session: &str) -> bool {
    let lines = output.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok());
    let mut summarized = false;
    for line in lines {
        let step = &line["step_update"];
        summarized |= step["step_type"] == "checkpoint"
            && step["state"] == "DONE"
            && step["conversation_id"] == session;
        if line["event"] == "result" {
            return summarized && line["result"]["status"] == "SUCCESS";
        }
    }
    false
}

/// Keeps the question before a large cold conversation from coming up for one that is small now.
fn remember_size(state: &AppState, thread_id: &str, left: f64) {
    let (_, Some(mut seen)) = load_claude_state(state, thread_id) else {
        return;
    };
    seen["contextTokens"] = json!(left.round() as u64);
    if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
        let _ = db.set_provider_cursor_field(thread_id, "claudeAgent", "claudeCache", &seen);
    }
}

#[cfg(all(test, unix))]
#[path = "idle_compaction_tests.rs"]
mod tests;
