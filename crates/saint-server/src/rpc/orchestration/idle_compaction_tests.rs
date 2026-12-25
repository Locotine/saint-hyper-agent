use super::super::{
    claude_live::tests::{provider_fixture, Fixture, THREAD},
    now_iso, save_persisted_resume_id,
};
use super::*;

const SESSION: &str = "native-1";

/// Compacts the way each real CLI does. A `slow` file beside it keeps it from ending, and a
/// `nothing` file makes it succeed without a summary.
const FAKE_CLI: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
args = sys.argv[1:]
here = os.path.dirname(os.path.abspath(__file__))
def out(value): print(json.dumps(value), flush=True)
def work():
    with open(os.path.join(here, "calls"), "a") as f: f.write(json.dumps(args) + "\n")
    if os.path.exists(os.path.join(here, "slow")): time.sleep(60)
summary = not os.path.exists(os.path.join(here, "nothing"))
if "app-server" in args:
    for line in sys.stdin:
        ask = json.loads(line)
        method, params = ask.get("method"), ask.get("params", {})
        if method == "thread/resume": out({"id": ask["id"], "result": {"thread": {"id": params["threadId"]}}})
        elif method == "thread/compact/start":
            out({"id": ask["id"], "result": {}})
            work()
            status = {"status": "completed"} if summary else {"status": "failed", "error": {"message": "no"}}
            out({"method": "turn/completed", "params": {"threadId": params["threadId"], "turn": status}})
        elif "id" in ask: out({"id": ask["id"], "result": {}})
elif "--conversation" in args:
    id = args[args.index("--conversation") + 1]
    work()
    if summary: out({"event": "step_update", "step_update": {"conversation_id": id, "state": "DONE", "step_type": "checkpoint"}})
    out({"event": "result", "result": {"conversation_id": id, "status": "SUCCESS", "response": ""}})
else:
    id = args[args.index("--resume") + 1]
    work()
    if summary: out({"type": "system", "subtype": "compact_boundary", "session_id": id, "compact_metadata": {"pre_tokens": 90000, "post_tokens": 4000}})
    out({"type": "result", "subtype": "success", "is_error": False, "session_id": id})
"#;

const PROVIDERS: [(&str, &str); 3] = [
    ("claudeAgent", "claude-sonnet-5-6"),
    ("codex", "gpt-5.5"),
    ("antigravity", "gemini-3-pro"),
];

/// A thread whose last turn ended this many minutes ago and left `used` of 200k tokens.
fn resting(provider: &str, model: &str, minutes: i64, used: u64) -> Fixture {
    let f = provider_fixture(provider, model, FAKE_CLI, "full-access");
    let mut settings = load_settings(&f.state);
    settings["idleCompactionEnabled"] = json!(true);
    *f.state.settings_cache.write().unwrap() = Some(settings);
    save_persisted_resume_id(&f.state, THREAD, provider, provider, "full-access", SESSION);
    let ended = Utc::now() - chrono::Duration::minutes(minutes);
    let ended = ended.to_rfc3339_opts(SecondsFormat::Millis, true);
    let db = f.state.db.as_ref().unwrap().lock().unwrap();
    db.upsert_projection_turn(
        THREAD, "turn-1", None, None, "completed", &ended, Some(&ended), Some(&ended), None, None,
        None, "[]",
    )
    .unwrap();
    db.update_thread_latest_turn(THREAD, Some("turn-1"), &ended).unwrap();
    let usage = json!({ "usedTokens": used, "maxTokens": 200_000, "compactsAutomatically": true });
    db.insert_thread_activity(
        "usage", THREAD, Some("turn-1"), "info", "context-window.updated", "Usage",
        &usage.to_string(), None, &ended,
    )
    .unwrap();
    drop(db);
    f
}

fn calls(f: &Fixture) -> usize {
    let calls = std::fs::read_to_string(f.root.join("calls")).unwrap_or_default();
    calls.lines().count()
}

async fn look(f: &Fixture, tried: &mut HashMap<String, String>) {
    sweep(&f.state, Utc::now(), tried).await;
}

#[tokio::test]
async fn every_cli_compacts_a_large_conversation_that_rests() {
    for (provider, model) in PROVIDERS {
        let f = resting(provider, model, 20, 120_000);
        let mut tried = HashMap::new();
        look(&f, &mut tried).await;
        assert_eq!(calls(&f), 1, "{provider}");
        assert_eq!(f.payloads("context-compaction").len(), 1, "{provider}");
        assert!(!f.state.turn_runtime.is_occupied(THREAD), "{provider}");
        // Its summary stands until the next turn.
        look(&f, &mut HashMap::new()).await;
        assert_eq!(calls(&f), 1, "{provider}");
        // It is no turn, so nothing says that one finished.
        let shell = |db: &saint_sqlite::SqliteStore| db.get_thread_shell_json(THREAD).unwrap();
        let thread = shell(&f.state.db.as_ref().unwrap().lock().unwrap()).unwrap();
        assert_eq!(thread["latestTurn"]["turnId"], "turn-1", "{provider}");
        let kept = load_persisted_resume_id(&f.state, THREAD, provider);
        assert_eq!(kept.as_deref(), Some(SESSION), "{provider}");
    }
}

#[tokio::test]
async fn a_cli_that_summarized_nothing_is_not_believed_or_asked_again() {
    for (provider, model) in PROVIDERS {
        let f = resting(provider, model, 20, 120_000);
        std::fs::write(f.root.join("nothing"), "").unwrap();
        let mut tried = HashMap::new();
        look(&f, &mut tried).await;
        look(&f, &mut tried).await;
        assert_eq!(calls(&f), 1, "{provider}");
        assert!(f.payloads("context-compaction").is_empty(), "{provider}");
    }
}

#[tokio::test]
async fn a_message_goes_ahead_of_the_compaction() {
    for (provider, model) in PROVIDERS {
        let f = resting(provider, model, 20, 120_000);
        std::fs::write(f.root.join("slow"), "").unwrap();
        let mut tried = HashMap::new();
        let started = std::time::Instant::now();
        let message = async {
            f.wait("the compaction", |f| calls(f) == 1).await;
            assert!(f.state.turn_runtime.has_occupied_threads());
            f.send("next", json!({})).await;
        };
        tokio::join!(look(&f, &mut tried), message);
        assert!(started.elapsed() < Duration::from_secs(30), "{provider}");
        assert!(f.payloads("context-compaction").is_empty(), "{provider}");
        // Its turn started.
        f.wait("the turn of the message", |f| {
            let db = f.state.db.as_ref().unwrap().lock().unwrap();
            let thread = db.get_thread_shell_json(THREAD).unwrap().unwrap();
            thread["latestTurn"]["turnId"] != "turn-1"
        })
        .await;
    }
}

#[tokio::test]
async fn other_threads_are_left_alone() {
    let (provider, model) = PROVIDERS[0];
    for (minutes, used) in [(5, 120_000), (90, 120_000), (20, 40_000)] {
        let f = resting(provider, model, minutes, used);
        look(&f, &mut HashMap::new()).await;
        assert_eq!(calls(&f), 0, "{minutes} minutes, {used} tokens");
    }
    let f = resting(provider, model, 20, 120_000);
    assert!(f.state.turn_runtime.occupy(THREAD, "other"));
    look(&f, &mut HashMap::new()).await;
    f.state.turn_runtime.release(THREAD, "other");
    let mut settings = load_settings(&f.state);
    settings["idleCompactionEnabled"] = json!(false);
    *f.state.settings_cache.write().unwrap() = Some(settings.clone());
    look(&f, &mut HashMap::new()).await;
    assert_eq!(calls(&f), 0);
    settings["idleCompactionEnabled"] = json!(true);
    *f.state.settings_cache.write().unwrap() = Some(settings);
    let now = now_iso();
    let archive = |db: &saint_sqlite::SqliteStore| {
        let set = "UPDATE projection_threads SET archived_at = ?1 WHERE thread_id = ?2";
        db.connection().execute(set, [now.as_str(), THREAD]).unwrap()
    };
    archive(&f.state.db.as_ref().unwrap().lock().unwrap());
    look(&f, &mut HashMap::new()).await;
    assert_eq!(calls(&f), 0);
}

#[test]
fn a_window_is_large_by_share_or_by_size() {
    let large = |usage: Value| is_large(&usage);
    assert!(large(json!({ "usedTokens": 60, "maxTokens": 200, "autoCompactThreshold": 100 })));
    assert!(large(json!({ "usedTokens": 250_000, "maxTokens": 1_000_000 })));
    assert!(large(json!({ "usedPercent": 70, "maxTokens": 100 })));
    assert!(!large(json!({ "usedTokens": 150_000, "maxTokens": 1_000_000 })));
    assert!(!large(json!({ "usedTokens": 90_000 })));
    assert!(!large(json!({})));
}
