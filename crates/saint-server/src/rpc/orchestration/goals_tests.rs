//! Goals against a fake Claude that logs its prompts. `<cli>.fail-at` names the prompt it fails
//! on, which ends a pursuit; it waits while `<cli>.wait` exists.

use super::super::claude_live::tests::{provider_fixture, Fixture, THREAD};
use super::*;

const FAKE_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, sys, time, uuid
log = __file__ + ".log"
def out(value):
    print(json.dumps({"session_id": "s-1", **value}), flush=True)
for line in sys.stdin:
    msg = json.loads(line)
    if msg["type"] == "control_request":
        out({"type": "control_response", "response": {"subtype": "success", "request_id": msg["request_id"], "response": {}}})
        continue
    text = msg["message"]["content"][-1]["text"]
    with open(log, "a") as f: f.write(json.dumps(text) + "\n")
    seen = len(open(log).readlines())
    out({"type": "system", "subtype": "init"})
    while os.path.exists(__file__ + ".wait"): time.sleep(0.02)
    failed = os.path.exists(__file__ + ".fail-at") and seen >= int(open(__file__ + ".fail-at").read())
    if not failed:
        out({"type": "assistant", "uuid": str(uuid.uuid4()), "parent_tool_use_id": None, "message": {"id": str(uuid.uuid4()), "content": [{"type": "text", "text": "ok"}]}})
    out({"type": "result", "subtype": "error_during_execution" if failed else "success", "is_error": failed, "result": "broken" if failed else "ok"})
"#;

fn fixture(fail_at: usize) -> Fixture {
    let f = provider_fixture("claudeAgent", "claude-opus-5-6", FAKE_CLAUDE, "full-access");
    std::fs::write(sidecar(&f, "fail-at"), fail_at.to_string()).unwrap();
    f
}

fn sidecar(f: &Fixture, name: &str) -> PathBuf {
    PathBuf::from(format!("{}.{name}", f.cli.display()))
}

fn prompts(f: &Fixture) -> Vec<String> {
    std::fs::read_to_string(sidecar(f, "log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

async fn update(f: &Fixture, fields: Value) {
    let mut command = json!({ "type": "thread.meta.update", "threadId": THREAD,
        "commandId": Uuid::new_v4().to_string() });
    let fields = fields.as_object().unwrap().clone();
    command.as_object_mut().unwrap().extend(fields);
    dispatch_command(f.state.clone(), command).await.unwrap();
}

fn thread(f: &Fixture) -> Value {
    shell(&f.state, THREAD).unwrap()
}

fn is_paused(f: &Fixture) -> bool {
    !thread(f)["goalPausedAt"].is_null()
}

fn user_messages(f: &Fixture) -> Vec<String> {
    let db = f.state.db.as_ref().unwrap().lock().unwrap();
    let all = db.list_thread_messages_json(THREAD).unwrap();
    all.iter()
        .filter(|message| message["role"] == "user")
        .map(|message| message["text"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn a_goal_runs_turn_after_turn_until_one_fails() {
    let f = fixture(3);
    update(&f, json!({ "goal": "Ship <it>" })).await;
    f.wait("the pause", is_paused).await;
    f.wait("the last turn", |f| f.turns_completed() == 3).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let prompts = prompts(&f);
    assert_eq!(prompts.len(), 3);
    for prompt in &prompts {
        assert!(prompt.starts_with("<saint_goal>\nThis thread"), "{prompt}");
        assert!(prompt.contains("<objective>\nShip &lt;it&gt;\n</objective>"));
        assert!(prompt.ends_with(CONTINUE));
    }
    // Nobody wrote these turns, so the chat shows no message for them.
    assert_eq!(user_messages(&f), [""; 0]);
    let triggers: Vec<_> = f
        .events()
        .into_iter()
        .filter(|event| event["type"] == "thread.goal-continuation-requested")
        .map(|event| event["payload"]["trigger"].clone())
        .collect();
    assert_eq!(
        triggers,
        ["goal-updated", "turn-completed", "turn-completed"]
    );

    // Resuming goes on; a restart of the server would too.
    std::fs::write(sidecar(&f, "fail-at"), "4").unwrap();
    update(&f, json!({ "goalPaused": false })).await;
    f.wait("the second pause", |f| {
        f.turns_completed() == 4 && is_paused(f)
    })
    .await;
    let count = self::prompts(&f).len();
    resume_after_start(&f.state);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(self::prompts(&f).len(), count);
}

#[tokio::test]
async fn a_first_goal_can_start_with_its_own_message() {
    let f = fixture(1);
    update(
        &f,
        json!({ "goal": "pause", "goalStartBehavior": "start-with-message" }),
    )
    .await;
    f.wait("the pause", |f| f.turns_completed() == 1 && is_paused(f))
        .await;
    assert_eq!(user_messages(&f), ["/goal -- pause"]);
    let prompts = prompts(&f);
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("<objective>\npause\n") && prompts[0].ends_with(CONTINUE));
    let events = f.events();
    let update = events
        .iter()
        .find(|e| e["type"] == "thread.meta-updated")
        .unwrap();
    assert_eq!(update["payload"]["goalStartBehavior"], "defer");
}

#[tokio::test]
async fn stop_pauses_the_goal_and_messages_wait_for_their_turn() {
    let f = fixture(99);
    std::fs::write(sidecar(&f, "wait"), "").unwrap();
    update(&f, json!({ "goal": "Ship" })).await;
    // Sent at once, before the goal turn has reached its provider.
    f.send("hello", json!({})).await;
    f.wait("the goal turn", |f| prompts(f).len() == 1).await;
    std::fs::remove_file(sidecar(&f, "wait")).unwrap();
    f.wait("the message", |f| prompts(f).len() >= 2).await;
    assert!(prompts(&f)[1].ends_with("\n\nhello"));
    f.wait("the goal again", |f| prompts(f).len() >= 3).await;
    assert!(prompts(&f)[2].ends_with(CONTINUE));
    std::fs::write(sidecar(&f, "wait"), "").unwrap();
    let command =
        json!({ "type": "thread.turn.interrupt", "commandId": "stop", "threadId": THREAD });
    dispatch_command(f.state.clone(), command).await.unwrap();
    assert!(is_paused(&f));
    std::fs::remove_file(sidecar(&f, "wait")).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let count = prompts(&f).len();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(prompts(&f).len(), count);
    // A paused goal stays out of the prompts.
    f.run("again", json!({})).await;
    assert_eq!(prompts(&f).last().unwrap(), "again");
}

#[tokio::test]
async fn plan_mode_holds_the_goal_back() {
    let f = fixture(1);
    let mode = |mode: &str| {
        json!({ "type": "thread.interaction-mode.set", "commandId": Uuid::new_v4().to_string(),
                "threadId": THREAD, "interactionMode": mode })
    };
    dispatch_command(f.state.clone(), mode("plan"))
        .await
        .unwrap();
    update(&f, json!({ "goal": "Ship" })).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(prompts(&f).is_empty() && !is_paused(&f));
    dispatch_command(f.state.clone(), mode("default"))
        .await
        .unwrap();
    f.wait("the goal turn", |f| prompts(f).len() == 1 && is_paused(f))
        .await;
}

#[tokio::test]
async fn a_long_goal_lives_in_a_private_file() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture(1);
    let files = || {
        std::fs::read_dir(folder(&f.state, THREAD))
            .map(|all| all.count())
            .unwrap_or_default()
    };
    let long = "Ship it. ".repeat(200);
    update(&f, json!({ "goal": long, "goalStartBehavior": "defer" })).await;
    let stored = thread(&f)["goal"].as_str().unwrap().to_string();
    let path = file_of(&f.state, THREAD, &stored).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), long);
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // Saving the reference again keeps its file; a new long goal replaces it.
    update(&f, json!({ "goal": stored, "goalStartBehavior": "defer" })).await;
    assert!(path.exists());
    update(
        &f,
        json!({ "goal": format!("New. {long}"), "goalStartBehavior": "defer" }),
    )
    .await;
    assert!(!path.exists() && files() == 1);
    update(&f, json!({ "goalAchieved": true })).await;
    assert_eq!(files(), 0);
    let achieved = {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.get_thread_json(THREAD).unwrap().unwrap()["goalAchievements"][0]["goal"].clone()
    };
    assert!(achieved
        .as_str()
        .unwrap()
        .starts_with("New. Ship it. Ship it."));
    // Only Saint's own files are ever read or removed.
    let foreign = f.root.join("goal-1.md");
    std::fs::write(&foreign, "mine").unwrap();
    for goal in [
        format!("{FILE_REFERENCE}{}", foreign.display()),
        format!(
            "{FILE_REFERENCE}{}/../goal-1.md",
            folder(&f.state, THREAD).display()
        ),
    ] {
        assert!(file_of(&f.state, THREAD, &goal).is_none());
    }
}

/// "auto" is chosen per turn: from the message, and a level higher after a failure.
#[tokio::test]
async fn auto_effort_follows_the_message() {
    const FAKE_CODEX: &str = r#"#!/usr/bin/env python3
import json, sys
def send(m): print(json.dumps(m), flush=True)
for line in sys.stdin:
    m = json.loads(line)
    method, id = m.get("method"), m.get("id")
    if method == "turn/start":
        with open(__file__ + ".log", "a") as f: f.write(json.dumps(m["params"].get("effort")) + "\n")
        send({"id": id, "result": {"turn": {"id": "n-1", "status": "inProgress", "items": []}}})
        failed = "break" in json.dumps(m["params"]["input"])
        send({"method": "turn/completed", "params": {"threadId": "c-1", "turn": {"id": "n-1", "status": "failed" if failed else "completed", "error": {"message": "broken"} if failed else None, "items": []}}})
    elif method == "thread/start" or method == "thread/resume":
        send({"id": id, "result": {"thread": {"id": "c-1"}, "model": "gpt-5.4"}})
    elif id is not None and method:
        send({"id": id, "result": {}})
"#;
    let f = provider_fixture("codex", "gpt-5.4", FAKE_CODEX, "full-access");
    let auto = json!({ "modelSelection": { "provider": "codex", "model": "gpt-5.4",
                                           "options": { "reasoningEffort": "auto" } } });
    f.run("Fix the typo", auto.clone()).await;
    f.run("Audit the security architecture", auto.clone()).await;
    f.run("break", auto.clone()).await;
    f.run("Fix the typo", auto).await;
    assert_eq!(prompts(&f), ["low", "high", "low", "medium"]);
}
