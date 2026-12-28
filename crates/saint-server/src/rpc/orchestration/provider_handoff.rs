//! Handing a thread to another provider in place (TypeScript `validateProviderHandoff` and
//! `applyProviderHandoff`). A turn starts its provider itself, so "the target is up" means here
//! that its next turn can start: the account is on and its CLI is found.

use serde_json::{json, Value};

use super::{
    cache_review, emit_domain_event, forget_claude_session, resolve_configured_binary,
    settle_thread_session,
    thread_metadata::{invariant_error, opt_string},
    warn_unsaved,
};
use crate::{
    rpc::server_and_provider::{load_settings, provider_instance_enabled},
    rpc_ws::RpcError,
    AppState,
};

const COMMAND: &str = "thread.meta.update";

pub(super) struct Handoff {
    thread_id: String,
    /// Names the outcome, so that the client that asked finds it.
    key: String,
    source: Value,
    target: Value,
    runtime_mode: Option<String>,
    /// Why the target cannot take over.
    refused: Option<String>,
}

impl Handoff {
    /// Looks at a handoff before anything changes. An error means it may not be asked for now.
    pub fn check(
        state: &AppState,
        payload: &Value,
        thread: &Value,
        command_id: Option<&str>,
    ) -> Result<Self, RpcError> {
        let thread_id = payload["threadId"].as_str().unwrap_or_default();
        let source = &thread["modelSelection"];
        let target = &payload["modelSelection"];
        let provider = target["provider"].as_str().unwrap_or_default();
        let shell = state.db.as_ref().and_then(|db| {
            let db = db.lock().ok()?;
            db.get_thread_shell_json(thread_id).ok().flatten()
        });
        let shell = shell.as_ref().unwrap_or(thread);
        let status = shell["session"]["status"].as_str();
        let waits = shell["hasPendingApprovals"] == true || shell["hasPendingUserInput"] == true;
        let problem = if provider.is_empty() {
            Some("A provider handoff needs a target model selection.".to_string())
        } else if source["provider"] == provider {
            Some(format!(
                "Thread '{thread_id}' already runs on '{provider}'; hand off to a new thread instead."
            ))
        } else if matches!(status, Some("starting" | "running")) {
            Some(format!("Thread '{thread_id}' still has a running turn."))
        } else if waits {
            Some(format!(
                "Thread '{thread_id}' is waiting for an approval or an answer."
            ))
        } else {
            None
        };
        if let Some(problem) = problem {
            return Err(invariant_error(COMMAND, problem));
        }
        let key = command_id.filter(|id| !id.trim().is_empty());
        Ok(Self {
            thread_id: thread_id.to_string(),
            key: key.map_or_else(|| uuid::Uuid::new_v4().to_string(), ToString::to_string),
            source: source.clone(),
            target: target.clone(),
            runtime_mode: thread["runtimeMode"].as_str().map(ToString::to_string),
            refused: refusal(state, thread_id, target),
        })
    }

    /// The command as it takes effect: a refused handoff leaves the thread on its source.
    pub fn effective(&self, payload: &Value, now: &str) -> Value {
        let mut payload = payload.clone();
        if self.refused.is_some() {
            payload["modelSelection"] = self.source.clone();
        } else {
            payload["handoff"] = json!({
                "sourceThreadId": self.thread_id,
                "sourceProvider": self.source["provider"],
                "importedAt": now,
                "bootstrapStatus": "completed",
            });
        }
        payload
    }

    pub fn is_refused(&self) -> bool {
        self.refused.is_some()
    }

    /// Leaves the source behind and records how the handoff went. Returns the event's sequence.
    pub fn finish(&self, state: &AppState, command_id: Option<&str>, now: &str) -> i64 {
        let provider = |selection: &Value| selection["provider"].as_str().unwrap_or("").to_string();
        let (from, to) = (provider(&self.source), provider(&self.target));
        let mut payload = json!({
            "sourceProvider": from,
            "sourceModel": self.source["model"],
            "targetProvider": to,
            "targetModel": self.target["model"],
            "sourceModelSelection": self.source,
            "targetModelSelection": self.target,
        });
        let (from, to) = (describe(&self.source), describe(&self.target));
        let (id, tone, kind, summary) = if let Some(reason) = &self.refused {
            payload["detail"] = json!(reason);
            (
                format!("provider-handoff-failed:{}", self.key),
                "error",
                "provider.handoff.failed",
                format!("Handoff to {to} failed; the thread stays on {from}."),
            )
        } else {
            let context = self.context(state);
            let characters = context.as_ref().map_or(0, |text| text.chars().count());
            // For the record only: a turn reads the conversation when it starts (`history`).
            payload["contextText"] = opt_string(&context);
            payload["contextCharacters"] = json!(characters);
            self.leave_source(state);
            (
                format!("provider-handoff:{}", self.key),
                "info",
                "provider.handoff",
                format!("Handed off from {from} to {to}"),
            )
        };
        if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
            let saved = db.insert_thread_activity(
                &id,
                &self.thread_id,
                None,
                tone,
                kind,
                &summary,
                &payload.to_string(),
                None,
                now,
            );
            warn_unsaved("provider handoff", saved);
        }
        let activity = json!({
            "id": id, "tone": tone, "kind": kind, "summary": summary, "payload": payload,
            "turnId": null, "createdAt": now,
        });
        emit_domain_event(
            state,
            "thread",
            &self.thread_id,
            "thread.activity-appended",
            command_id,
            json!({ "threadId": self.thread_id, "activity": activity }),
        )
    }

    /// What the target reads of the conversation so far.
    fn context(&self, state: &AppState) -> Option<String> {
        let db = state.db.as_ref()?.lock().ok()?;
        let thread = db.get_thread_json(&self.thread_id).ok().flatten()?;
        let [from, to] = [&self.source, &self.target].map(|s| s["provider"].as_str());
        crate::provider_runtime::build_handoff_bootstrap_context(
            thread["title"].as_str().unwrap_or("Thread"),
            &format!(
                "provider handoff {} -> {}",
                from.unwrap_or_default(),
                to.unwrap_or_default()
            ),
            thread["messages"].as_array()?,
        )
    }

    /// The source's own conversation ends here. Were it kept, handing the thread back would
    /// continue it without what was said in between.
    fn leave_source(&self, state: &AppState) {
        if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
            warn_unsaved(
                "end of the source's session",
                db.clear_provider_session_runtime(&self.thread_id),
            );
        }
        forget_claude_session(state, &self.thread_id);
        let provider = self.target["provider"].as_str();
        settle_thread_session(
            state,
            &self.thread_id,
            "ready",
            provider,
            self.target["instanceId"].as_str().or(provider),
            self.runtime_mode.as_deref(),
            None,
        );
    }
}

fn refusal(state: &AppState, thread_id: &str, target: &Value) -> Option<String> {
    if cache_review::is_open(state, thread_id) {
        return Some(
            "Finish or cancel the saved Claude send before handing this thread off.".into(),
        );
    }
    let provider = target["provider"].as_str().unwrap_or_default();
    let instance = target["instanceId"].as_str().unwrap_or(provider);
    if !provider_instance_enabled(&load_settings(state), provider, instance) {
        return Some(format!("{} is disabled in Settings.", name(provider)));
    }
    resolve_configured_binary(state, provider, instance)
        .is_none()
        .then(|| format!("{} CLI is not installed on this host.", name(provider)))
}

/// `PROVIDER_DISPLAY_NAMES` of the contracts.
fn name(provider: &str) -> &str {
    match provider {
        "codex" => "Codex",
        "claudeAgent" => "Claude",
        "antigravity" => "Antigravity",
        "opencode" => "OpenCode",
        other => other,
    }
}

fn describe(selection: &Value) -> String {
    let provider = name(selection["provider"].as_str().unwrap_or_default());
    let model = selection["model"].as_str().unwrap_or_default();
    format!("{provider} ({model})")
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{
        claude_live::tests::{provider_fixture, Fixture, THREAD},
        dispatch_command, load_persisted_resume_id, now_iso, save_persisted_resume_id,
    };
    use super::*;

    async fn hand_to(f: &Fixture, provider: &str, model: &str, id: &str) -> Result<(), String> {
        let command = json!({
            "type": "thread.meta.update", "commandId": id, "threadId": THREAD,
            "createdAt": now_iso(), "providerHandoff": true,
            "modelSelection": { "provider": provider, "instanceId": provider, "model": model },
        });
        let done = dispatch_command(f.state.clone(), command).await;
        done.map(|_| ()).map_err(|error| error.message)
    }

    fn thread(f: &Fixture) -> Value {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.get_thread_json(THREAD).unwrap().unwrap()
    }

    #[tokio::test]
    async fn a_handoff_leaves_the_source_or_does_not_happen() {
        let f = provider_fixture("claudeAgent", "c", "#!/bin/sh\n", "full-access");
        let mut settings = load_settings(&f.state);
        settings["providers"]["codex"] = json!({ "binaryPath": f.cli });
        settings["providers"]["antigravity"] = json!({ "binaryPath": f.root.join("missing") });
        crate::rpc::server_and_provider::save_settings(&f.state, &settings).unwrap();
        let resumes = |provider: &str| load_persisted_resume_id(&f.state, THREAD, provider);
        let remember = |provider: &str, id: &str| {
            save_persisted_resume_id(&f.state, THREAD, provider, provider, "full-access", id);
        };
        remember("claudeAgent", "s1");

        let same = hand_to(&f, "claudeAgent", "d", "h0").await.unwrap_err();
        assert!(same.contains("already runs on"), "{same}");
        let settle = |status: &str| {
            let name = Some("claudeAgent");
            settle_thread_session(&f.state, THREAD, status, name, name, None, None);
        };
        settle("running");
        let busy = hand_to(&f, "codex", "g", "h0").await.unwrap_err();
        assert!(busy.contains("running turn"), "{busy}");
        settle("ready");

        hand_to(&f, "antigravity", "g", "h1").await.unwrap();
        let after = thread(&f);
        assert_eq!(after["modelSelection"]["provider"], "claudeAgent");
        assert_eq!(resumes("claudeAgent").as_deref(), Some("s1"));
        let row = after["activities"].as_array().unwrap().last().unwrap();
        assert_eq!(row["id"], "provider-handoff-failed:h1");
        let detail = "Antigravity CLI is not installed on this host.";
        assert_eq!(row["payload"]["detail"], detail);

        hand_to(&f, "codex", "g", "h2").await.unwrap();
        let after = thread(&f);
        assert_eq!(after["modelSelection"]["provider"], "codex");
        assert_eq!(after["session"]["providerName"], "codex");
        assert_eq!(after["handoff"]["sourceProvider"], "claudeAgent");
        let rows = after["activities"].as_array().unwrap();
        let row = rows.iter().find(|row| row["id"] == "provider-handoff:h2");
        let summary = "Handed off from Claude (c) to Codex (g)";
        assert_eq!(row.unwrap()["summary"], summary);

        // Back again: Claude must not continue without what Codex heard.
        remember("codex", "s2");
        hand_to(&f, "claudeAgent", "c", "h3").await.unwrap();
        assert_eq!(resumes("claudeAgent"), None);
    }
}
