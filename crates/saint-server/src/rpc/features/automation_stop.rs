//! "Stop when …": after each successful run a model reads what the run said and decides
//! whether its automation is done (TypeScript `evaluateCompletionPolicy`).
use std::{collections::BTreeSet, sync::Mutex, time::Duration};

use serde_json::{json, Value};

use super::publish_finished_run;
use crate::{
    rpc::{
        text_generation,
        text_prompts::{automation_stop, StopCheck},
    },
    rpc_ws::RpcError,
    AppState,
};

const TIMEOUT: Duration = Duration::from_secs(120);
const MAX_REASON_CHARS: usize = 1_000;

/// At most two model calls at once.
static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
/// Automations being checked. They start no new run until it is known whether they go on.
static CHECKING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn checking() -> std::sync::MutexGuard<'static, BTreeSet<String>> {
    CHECKING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn is_checking(automation_id: &str) -> bool {
    checking().contains(automation_id)
}

/// Frees the automation however its check ends.
struct Turn(String);
impl Drop for Turn {
    fn drop(&mut self) {
        checking().remove(&self.0);
    }
}

/// Checks in the background every automation whose last run was not checked yet.
pub(super) fn spawn_due(state: &AppState) {
    let due = {
        let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) else {
            return;
        };
        db.automation_runs_to_check_for_stop()
    };
    let due = due.unwrap_or_else(|error| {
        tracing::warn!(%error, "could not list automations to check for their stop condition");
        Vec::new()
    });
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    for (definition, run) in due {
        let id = definition["id"].as_str().unwrap_or_default().to_string();
        if !checking().insert(id.clone()) {
            continue;
        }
        let (state, turn) = (state.clone(), Turn(id));
        runtime.spawn(async move {
            let _slot = SLOTS.acquire().await;
            check(&state, &definition, &run).await;
            drop(turn);
        });
    }
}

async fn check(state: &AppState, definition: &Value, run: &Value) {
    let asked = tokio::time::timeout(TIMEOUT, ask(state, definition, run)).await;
    let answer = match asked {
        Ok(Ok(answer)) => Ok(answer),
        Ok(Err(error)) => Err(format!("Stop check failed: {}", error.message)),
        Err(_) => Err("Stop check timed out.".to_string()),
    };
    // A failed check is recorded too: the user sees why the automation goes on.
    let failed = answer.is_err();
    let (matched, confidence, reason) = match &answer {
        Ok(answer) => (
            answer["stopMatched"] == true,
            answer["confidence"].as_f64().unwrap_or(0.0).clamp(0.0, 1.0),
            answer["reason"].as_str().unwrap_or_default(),
        ),
        Err(reason) => (false, 0.0, reason.as_str()),
    };
    let reason: String = reason.trim().chars().take(MAX_REASON_CHARS).collect();
    let reason = match reason.trim_end() {
        "" => "No reason given.",
        reason => reason,
    };
    let evaluation = json!({ "stopMatched": matched, "confidence": confidence, "reason": reason });
    let run_id = run["id"].as_str().unwrap_or_default();
    let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) else {
        return;
    };
    match db.record_automation_stop_check(definition, run_id, &evaluation, failed) {
        Ok(Some((run, _))) => publish_finished_run(state, &db, run),
        Ok(None) => {}
        Err(error) => tracing::warn!(%run_id, %error, "could not save an automation stop check"),
    }
}

async fn ask(state: &AppState, definition: &Value, run: &Value) -> Result<Value, RpcError> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let thread = run["threadId"]
        .as_str()
        .ok_or_else(|| RpcError::new("the run has no thread."))?;
    let messages = {
        let db = state.db.as_ref().and_then(|db| db.lock().ok());
        db.ok_or_else(|| RpcError::new("Database unavailable"))?
            .list_thread_messages_json(thread)
            .map_err(|e| RpcError::new(e.to_string()))?
    };
    // Only what this run said is evidence, not what earlier runs in the thread did.
    let own: Vec<&Value> = messages
        .iter()
        .filter(|message| {
            message["id"] == run["messageId"]
                || (run["turnId"].is_string() && message["turnId"] == run["turnId"])
        })
        .collect();
    let said = |role: &str| -> Vec<&str> {
        let of_role = own.iter().filter(|message| message["role"] == role);
        of_role
            .filter_map(|message| message["text"].as_str())
            .collect()
    };
    let context: Vec<String> = own[own.len().saturating_sub(8)..]
        .iter()
        .map(|message| format!("{}: {}", text(&message["role"]), text(&message["text"])))
        .collect();
    let prompt = automation_stop(&StopCheck {
        name: &text(&definition["name"]),
        prompt: &text(&definition["prompt"]),
        stop_when: &text(&definition["completionPolicy"]["stopWhen"]),
        user: said("user").first().copied().unwrap_or_default(),
        assistant: &said("assistant").join("\n\n"),
        context: &context.join("\n\n"),
    });
    let writer = text_generation::writer(state, &definition["modelSelection"]);
    let payload = json!({ "textGenerationModelSelection": writer });
    text_generation::write(state, &payload, "stop", &prompt).await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::rpc::orchestration::now_iso;

    /// An automation that ran once in thread `t`, where an earlier run had said other things.
    fn ran(state: &AppState, id: &str) -> String {
        let run = format!("{id}-run");
        let definition = saint_sqlite::repo_features::AutomationCreateParams {
            automation_id: id.into(),
            project_id: "p-1".into(),
            source_thread_id: None,
            name: "Watch".into(),
            prompt: "check the build".into(),
            schedule_json: r#"{"type":"interval","everySeconds":600}"#.into(),
            enabled: true,
            next_run_at: Some("2100-01-01T00:00:00.000Z".into()),
            model_selection_json: r#"{"provider":"antigravity","model":"x"}"#.into(),
            provider_options_json: None,
            runtime_mode: "full-access".into(),
            interaction_mode: "default".into(),
            worktree_mode: "local".into(),
            mode: "dedicated".into(),
            target_thread_id: Some("t".into()),
            proposal_state: None,
            notification_policy: "all".into(),
            heartbeat_cooldown_seconds: 0,
            max_iterations: None,
            stop_after_consecutive_failures: None,
            completion_policy_json:
                r#"{"type":"ai-evaluated","stopWhen":"the build is green","confidenceThreshold":0.8}"#
                    .into(),
            minimum_interval_seconds: 60,
            max_runtime_seconds: None,
            retry_policy_json: "{}".into(),
            misfire_policy: "skip".into(),
            acknowledged_risks_json: "[]".into(),
            managed_by_project: false,
        };
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.create_automation_full(&definition).unwrap();
        db.create_automation_run(
            &run,
            id,
            "p-1",
            Some("t"),
            None,
            "running",
            None,
            None,
            Some("m-2"),
            r#"{"completionPolicyVersion":1}"#,
        )
        .unwrap();
        db.finish_automation_run(&run, Some("turn-2"), "succeeded", Some("All green"))
            .unwrap();
        run
    }

    fn read(state: &AppState, automation: &str, run: &str) -> (Value, Value) {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        (
            db.get_automation_json(automation).unwrap().unwrap(),
            db.get_automation_run_json(run).unwrap().unwrap(),
        )
    }

    async fn settle(state: &AppState, automation: &str) {
        spawn_due(state);
        assert!(is_checking(automation));
        for _ in 0..400 {
            if !is_checking(automation) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the stop check never ended");
    }

    #[tokio::test]
    async fn an_automation_stops_once_its_condition_holds() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = AppState::with_db(None, None);
        std::sync::Arc::make_mut(&mut state.config).state_dir = dir.path().join("state");
        let answer = text_generation::tests::fake_writer(&state, dir.path());
        let say = |text: &str| std::fs::write(&answer, text).unwrap();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            let now = now_iso();
            db.upsert_project(
                "p-1", "project", "Demo", "/tmp", None, "[]", false, None, &now, &now,
            )
            .unwrap();
            db.upsert_thread(
                "t",
                "p-1",
                "T",
                "{}",
                "full-access",
                "default",
                None,
                None,
                "local",
                &now,
                &now,
            )
            .unwrap();
            for (id, turn, role, text) in [
                ("m-1", Some("turn-1"), "assistant", "old words"),
                ("m-2", None, "user", "check the build"),
                ("m-3", Some("turn-2"), "assistant", "All green"),
            ] {
                db.insert_thread_message("t", id, turn, role, text, false, &now)
                    .unwrap();
            }
        }

        // Not sure enough: it goes on, and the reason shows in the run.
        say(r#"{"stopMatched":true,"confidence":0.5,"reason":"Maybe."}"#);
        let run = ran(&state, "a-unsure");
        settle(&state, "a-unsure").await;
        let (definition, run) = read(&state, "a-unsure", &run);
        assert_eq!(definition["enabled"], true);
        assert_eq!(run["result"]["summary"], "Maybe.");
        let asked = std::fs::read_to_string(dir.path().join("asked")).unwrap();
        assert!(
            asked.contains("Stop condition:\nthe build is green\n"),
            "{asked}"
        );
        assert!(asked.contains("user: check the build\n\nassistant: All green"));
        assert!(!asked.contains("old words"));
        // One check for each run.
        spawn_due(&state);
        assert!(!is_checking("a-unsure"));

        say(r#"{"stopMatched":true,"confidence":0.9,"reason":"The build is green."}"#);
        let run = ran(&state, "a-done");
        settle(&state, "a-done").await;
        let (definition, run) = read(&state, "a-done", &run);
        assert_eq!(definition["enabled"], false);
        assert_eq!(definition["disabledReason"], "completion");
        assert_eq!(run["result"]["summary"], "Stopped: The build is green.");
        assert_eq!(run["result"]["completionEvaluation"]["stopMatched"], true);

        say("nothing");
        let run = ran(&state, "a-failed");
        settle(&state, "a-failed").await;
        let (definition, run) = read(&state, "a-failed", &run);
        assert_eq!(definition["enabled"], true);
        assert_eq!(run["result"]["severity"], "warning");
        let summary = run["result"]["summary"].as_str().unwrap();
        assert!(summary.starts_with("Stop check failed: "), "{summary}");

        // The user changed the automation while the model was reading.
        let run = ran(&state, "a-changed");
        let (mut before, _) = read(&state, "a-changed", &run);
        before["prompt"] = json!("something else");
        let stop = json!({ "stopMatched": true, "confidence": 1.0, "reason": "Done." });
        let db = state.db.as_ref().unwrap().lock().unwrap();
        let (_, stopped) = db
            .record_automation_stop_check(&before, &run, &stop, false)
            .unwrap()
            .unwrap();
        assert!(!stopped);
    }
}
