//! Claude turns against a fake CLI that speaks stream-json: it logs each launch and every
//! input line, and like Claude Code reports `modelUsage` and cost for the whole process.

use std::{collections::HashSet, os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};

use super::super::*;
use super::*;

const FAKE_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
log = open(__file__ + ".log", "a")
def note(kind, value):
    log.write(json.dumps([kind, os.getpid(), value]) + "\n"); log.flush()
def out(value):
    value.setdefault("session_id", session)
    print(json.dumps(value), flush=True)
def flag(name):
    return args[args.index(name) + 1] if name in args else None
session = flag("--resume") or "sess-%d" % os.getpid()
mcp = flag("--mcp-config")
note("launch", {"args": args, "token": json.load(open(mcp))["mcpServers"]["saint"]["headers"]["Authorization"][7:] if mcp else None})
turns = 100 if "--resume" in args else 0
model = flag("--model")
def result(**extra):
    global turns
    turns += 1
    out({"type": "result", "subtype": "success", "is_error": False, "result": "done", "fast_mode_state": "off",
         "usage": {"input_tokens": 10, "cache_read_input_tokens": 30, "cache_creation_input_tokens": 0, "output_tokens": 5},
         "modelUsage": {"m": {"inputTokens": 10 * turns, "cacheReadInputTokens": 30 * turns, "cacheCreationInputTokens": 0, "outputTokens": 5 * turns, "contextWindow": 200000}},
         "total_cost_usd": 0.5 * turns, **extra})
started = tasks = False
for line in sys.stdin:
    msg = json.loads(line)
    if msg["type"] == "control_request":
        request = msg["request"]
        note("control", request)
        kind = request["subtype"]
        response = {}
        if kind == "get_context_usage":
            response = {"totalTokens": 45, "maxTokens": 200000}
        elif kind == "mcp_status":
            response = {"mcpServers": [{"name": "docs", "status": "connected", "tools": [{}, {}], "config": {"command": "x"}}]}
        elif kind == "interrupt":
            response = {"still_queued": []}
        if tasks and kind == "get_context_usage":
            tasks = False
            out({"type": "system", "subtype": "background_tasks_changed", "tasks": []})
        out({"type": "control_response", "response": {"subtype": "success", "request_id": msg["request_id"], "response": response}})
        if kind == "interrupt" and not stuck:
            result(subtype="error_during_execution", is_error=True, result=None)
        continue
    text = msg["message"]["content"][-1]["text"]
    note("prompt", text)
    stuck = "stuck" in text
    if not started:
        started = True
        out({"type": "system", "subtype": "init", "fast_mode_state": "off"})
    if "slow" in text or stuck:
        waiting = msg["uuid"]
        out({"type": "assistant", "message": {"id": "slow", "usage": {"input_tokens": 7, "output_tokens": 1}, "content": [{"type": "text", "text": "working"}]}})
        continue
    if "one result" in text:
        # Read between two tool calls: one result answers both messages.
        result(result="both", user_message_uuids=[waiting, msg["uuid"]])
        continue
    if "two results" in text:
        result(result="first", user_message_uuids=[waiting])
    if "leave " in text:
        out({"type": "assistant", "message": {"id": "cut", "content": [{"type": "text", "text": "half"}]}})
        os._exit(int(text.split("leave ")[1]))
    if "emit [" in text:
        for value in json.loads(text[text.index("["):]): out(value)
        result()
        continue
    if text == "/compact":
        out({"type": "system", "subtype": "compact_boundary"})
        result()
        continue
    if "background" in text:
        tasks = True
        out({"type": "system", "subtype": "background_tasks_changed", "tasks": [{"task_id": "b1"}]})
    if "save-file" in text:
        open("made.md", "w").write(text)
    if "login" in text:
        out({"type": "assistant", "error": "authentication_failed", "message": {"content": [{"type": "text", "text": "Not logged in"}]}})
        result(is_error=True, result="Not logged in")
        continue
    if "task" in text:
        name, use, answer = json.loads(text[text.index("["):])
        out({"type": "assistant", "message": {"id": "t", "content": [{"type": "tool_use", "id": "tu", "name": name, "input": use}]}})
        out({"type": "user", "tool_use_result": answer, "message": {"content": [{"type": "tool_result", "tool_use_id": "tu", "content": "ok"}]}})
    reply = "re: " + text
    out({"type": "assistant", "message": {"id": "msg-%d" % turns, "usage": {"input_tokens": 10, "cache_read_input_tokens": 30, "output_tokens": 2}, "content": [{"type": "text", "text": reply}]}})
    result(result=reply)
    if "crash" in text:
        # After the context usage request, while the process waits for its next turn.
        sys.stdin.readline()
        os._exit(3)
note("eof", None)
"#;

pub(crate) struct Fixture {
    pub state: Arc<AppState>,
    pub root: PathBuf,
    pub cli: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub(crate) const THREAD: &str = "t-claude";

pub(crate) fn fixture() -> Fixture {
    provider_fixture(
        "claudeAgent",
        "claude-sonnet-5-5",
        FAKE_CLAUDE,
        "full-access",
    )
}

/// A thread of `provider` whose CLI is `script`.
pub(crate) fn provider_fixture(
    provider: &str,
    model: &str,
    script: &str,
    runtime_mode: &str,
) -> Fixture {
    let (mut state, root) = crate::rpc::features::tests::test_state();
    // A port turns the gateway on; nothing listens, and the fake CLI never connects.
    Arc::make_mut(&mut Arc::get_mut(&mut state).unwrap().config).port = 9;
    let cli = root.join("cli");
    std::fs::write(&cli, script).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::create_dir_all(state.config.settings_path.parent().unwrap()).unwrap();
    std::fs::write(
        &state.config.settings_path,
        json!({ "providers": { provider: { "binaryPath": cli } } }).to_string(),
    )
    .unwrap();
    let workspace = root.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let now = now_iso();
    state
        .db
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .upsert_thread(
            THREAD,
            "p-1",
            "Provider thread",
            &json!({ "provider": provider, "model": model }).to_string(),
            runtime_mode,
            "default",
            None,
            workspace.to_str(),
            "worktree",
            &now,
            &now,
        )
        .unwrap();
    Fixture { state, root, cli }
}

impl Fixture {
    /// Turns the thread into a chat of a Hub that lives in `folder`.
    pub fn use_hub(&self, folder: &Path) {
        let now = now_iso();
        let folder = folder.to_str().unwrap();
        let db = self.state.db.as_ref().unwrap().lock().unwrap();
        db.upsert_project(
            "p-1", "group", "Hub", folder, None, "[]", false, None, &now, &now,
        )
        .unwrap();
    }

    /// Sends a prompt; `extra` overrides fields of the command.
    pub async fn send(&self, text: &str, extra: Value) {
        let id = Uuid::new_v4().to_string();
        let mut command = json!({
            "type": "thread.turn.start",
            "commandId": format!("cmd-{id}"),
            "threadId": THREAD,
            "message": { "messageId": format!("m-{id}"), "role": "user", "text": text, "attachments": [] },
            "createdAt": now_iso(),
        });
        command
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        dispatch_command(self.state.clone(), command).await.unwrap();
    }

    pub async fn wait(&self, what: &str, ready: impl Fn(&Self) -> bool) {
        for _ in 0..1500 {
            if ready(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}: {:?}", self.trace(0));
    }

    pub fn turns_completed(&self) -> usize {
        self.payloads("checkpoint.captured").len()
    }

    pub async fn run(&self, text: &str, extra: Value) {
        let done = self.turns_completed();
        self.send(text, extra).await;
        self.wait(text, |f| f.turns_completed() > done).await;
    }

    async fn interrupt(&self) {
        dispatch_command(
            self.state.clone(),
            json!({ "type": "thread.turn.interrupt", "commandId": Uuid::new_v4().to_string(), "threadId": THREAD, "createdAt": now_iso() }),
        )
        .await
        .unwrap();
    }

    pub fn events(&self) -> Vec<Value> {
        replay_events(&self.state, 0, Some(THREAD))
            .unwrap()
            .as_array()
            .unwrap()
            .clone()
    }

    pub fn payloads(&self, kind: &str) -> Vec<Value> {
        self.events()
            .iter()
            .map(|event| event["payload"]["activity"].clone())
            .filter(|activity| activity["kind"] == kind)
            .map(|activity| activity["payload"].clone())
            .collect()
    }

    /// The provider runtime journal of the thread, oldest first.
    pub fn journal(&self) -> Vec<Value> {
        let db = self.state.db.as_ref().unwrap().lock().unwrap();
        let mut statement = db
            .connection()
            .prepare("SELECT event_json FROM provider_runtime_events ORDER BY sequence")
            .unwrap();
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap();
        rows.map(|row| serde_json::from_str(&row.unwrap()).unwrap())
            .collect()
    }

    pub fn journal_types(&self) -> Vec<String> {
        let types = self.journal().into_iter();
        types
            .map(|event| event["type"].as_str().unwrap().to_string())
            .collect()
    }

    /// The event sequence from `from` on, as short labels.
    fn trace(&self, from: usize) -> Vec<String> {
        self.events()[from..]
            .iter()
            .map(|event| {
                let payload = &event["payload"];
                match event["type"].as_str().unwrap() {
                    "thread.session-set" => format!(
                        "session:{}{}",
                        payload["session"]["status"].as_str().unwrap(),
                        if payload["session"]["activeTurnId"].is_null() {
                            ""
                        } else {
                            "+turn"
                        }
                    ),
                    "thread.activity-appended" => {
                        payload["activity"]["kind"].as_str().unwrap().to_string()
                    }
                    "thread.message-sent" => {
                        format!("message:{}", payload["role"].as_str().unwrap())
                    }
                    kind => kind.trim_start_matches("thread.").to_string(),
                }
            })
            .collect()
    }

    pub fn log(&self, kind: &str) -> Vec<(u64, Value)> {
        std::fs::read_to_string(format!("{}.log", self.cli.display()))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|entry| entry[0] == kind)
            .map(|entry| (entry[1].as_u64().unwrap(), entry[2].clone()))
            .collect()
    }

    fn launches(&self) -> usize {
        self.log("launch").len()
    }

    fn controls(&self, subtype: &str) -> Vec<Value> {
        self.log("control")
            .into_iter()
            .map(|(_, request)| request)
            .filter(|request| request["subtype"] == subtype)
            .collect()
    }

    fn idle(&self) -> bool {
        self.state.claude_processes.is_idle(THREAD)
    }
}

/// The part of a turn between its request and its first output.
fn start_of(trace: &[String]) -> Vec<&str> {
    let end = trace.iter().position(|e| e == "turn.started").unwrap() + 1;
    trace[..end].iter().map(String::as_str).collect()
}

#[tokio::test]
async fn a_thread_keeps_one_process_and_publishes_typescript_events() {
    let f = fixture();
    f.run("one", json!({})).await;
    let first = f.trace(0);
    assert_eq!(
        start_of(&first),
        [
            "message:user",
            "turn-start-requested",
            "session:starting",
            "session:ready",
            "context-window.configured",
            "session:ready",
            "session:running+turn",
            "turn.started",
        ]
    );
    assert_eq!(
        f.payloads("context-window.configured"),
        [json!({ "cleared": true })]
    );
    let tail: Vec<&str> = first.iter().map(String::as_str).rev().take(6).collect();
    assert_eq!(
        tail,
        [
            "checkpoint.captured",
            "turn-diff-completed",
            "turn.completed",
            "session:ready",
            "message:assistant",
            "context-window.updated",
        ]
    );
    assert_eq!(
        f.journal_types(),
        [
            "session.started",
            "session.configured",
            "session.state.changed",
            "turn.started",
            "session.configured",
            "thread.token-usage.updated",
            "item.completed",
            "turn.completed",
        ]
    );
    // Clients settle a running turn on a `ready` session that does not predate it.
    let events = f.events();
    let requested = events
        .iter()
        .find(|e| e["type"] == "thread.turn-start-requested")
        .unwrap();
    let early = events
        .iter()
        .find(|e| e["type"] == "thread.session-set" && e["payload"]["session"]["status"] == "ready")
        .unwrap();
    assert!(
        early["payload"]["session"]["updatedAt"].as_str()
            < requested["payload"]["createdAt"].as_str()
    );

    let from = events.len();
    f.run("two", json!({})).await;
    assert_eq!(
        start_of(&f.trace(from)),
        [
            "message:user",
            "turn-start-requested",
            "session:running",
            "session:running+turn",
            "turn.started",
        ]
    );
    assert_eq!(f.launches(), 1);
    let prompts = f.log("prompt");
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0].0, prompts[1].0);
    // The CLI said "off" in both `init` and its results: published once.
    assert_eq!(f.payloads("fast-mode.state"), [json!({ "state": "off" })]);

    // Each turn gets its own share of the process totals, and Stats counts both.
    let turn = json!({
        "state": "completed",
        "provider": "claudeAgent",
        "claudeResultObserved": true,
        "tokenAccountingVersion": 1,
        "mainLoopTokens": 45,
        "mainLoopCacheReadTokens": 30,
        "modelUsage": { "m": { "inputTokens": 40, "outputTokens": 5, "totalTokens": 45,
            "cacheReadInputTokens": 30, "cacheCreationInputTokens": 0 } },
        "totalCostUsd": 0.5,
    });
    assert_eq!(f.payloads("turn.completed"), [turn.clone(), turn]);
    let deltas = f
        .state
        .db
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .token_deltas(None)
        .unwrap();
    assert_eq!(deltas.iter().map(|d| d.tokens).sum::<u64>(), 90);
}

#[tokio::test]
async fn options_change_live_and_spawn_fixed_ones_restart_with_resume() {
    let f = fixture();
    let select = |model: &str, options: Value| json!({ "modelSelection": { "provider": "claudeAgent", "model": model, "options": options } });
    f.run(
        "one",
        select("claude-sonnet-5-5", json!({ "effort": "low" })),
    )
    .await;
    let mut plan = select("claude-opus-5-5", json!({ "effort": "high" }));
    plan["interactionMode"] = json!("plan");
    f.run("two", plan).await;
    assert_eq!(f.launches(), 1);
    assert_eq!(
        f.controls("set_model"),
        [json!({ "subtype": "set_model", "model": "claude-opus-5-5" })]
    );
    assert_eq!(
        f.controls("apply_flag_settings"),
        [json!({ "subtype": "apply_flag_settings", "settings": { "effortLevel": "high" } })]
    );
    assert_eq!(f.controls("set_permission_mode")[0]["mode"], "plan");
    // A model switch announces the window again.
    assert_eq!(f.payloads("context-window.configured").len(), 2);

    // Leaving plan mode restores full access in the same process.
    f.run(
        "three",
        select("claude-opus-5-5", json!({ "effort": "high" })),
    )
    .await;
    assert_eq!(f.launches(), 1);
    assert_eq!(
        f.controls("set_permission_mode")[1]["mode"],
        "bypassPermissions"
    );

    let session = format!("sess-{}", f.log("launch")[0].0);
    f.run(
        "four",
        select("claude-opus-5-5", json!({ "autoCompactWindow": "200k" })),
    )
    .await;
    let launches = f.log("launch");
    assert_eq!(launches.len(), 2);
    let args: Vec<&str> = launches[1].1["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    let value = |flag: &str| args[args.iter().position(|a| *a == flag).unwrap() + 1];
    assert_eq!(value("--resume"), session);
    assert_eq!(
        serde_json::from_str::<Value>(value("--settings")).unwrap(),
        json!({ "autoCompactEnabled": true, "autoCompactWindow": 200_000 })
    );
    assert_eq!(
        f.payloads("context-window.configured").last().unwrap(),
        &json!({ "maxTokens": 200_000 })
    );
    // The first result of a resumed process carries the session's old totals: not this turn's.
    let resumed = f.payloads("turn.completed").pop().unwrap();
    assert_eq!(resumed["mainLoopTokens"], 45);
    assert!(resumed["modelUsage"].is_null() && resumed["totalCostUsd"].is_null());
}

#[tokio::test]
async fn an_interrupted_turn_keeps_the_process_unless_claude_is_stuck() {
    let f = fixture();
    f.send("slow", json!({})).await;
    f.wait("slow output", |f| {
        f.trace(0).iter().any(|e| e == "message:assistant")
    })
    .await;
    f.interrupt().await;
    f.wait("interrupt", |f| f.turns_completed() == 1).await;
    let trace = f.trace(0);
    let at = |label: &str| trace.iter().position(|e| e == label).unwrap();
    assert!(at("turn-interrupt-requested") < at("session:interrupted"));
    assert!(at("session:interrupted") < at("turn.completed"));
    let completed = &f.payloads("turn.completed")[0];
    assert_eq!(completed["state"], "interrupted");
    assert_eq!(completed["claudeResultObserved"], true);
    assert!(f.idle());

    f.run("after", json!({})).await;
    assert_eq!(f.launches(), 1);

    f.send("stuck", json!({})).await;
    f.wait("stuck prompt", |f| f.log("prompt").len() == 3).await;
    f.wait("stuck output", |f| {
        f.payloads("turn.started").len() == 3 && f.trace(0).last().unwrap() == "message:assistant"
    })
    .await;
    f.interrupt().await;
    f.wait("kill", |f| f.turns_completed() == 3).await;
    assert!(!f.idle());
    assert_eq!(
        f.payloads("turn.completed")[2]["claudeResultObserved"],
        false
    );
    f.run("again", json!({})).await;
    assert_eq!(f.launches(), 2);
}

#[tokio::test]
async fn a_steer_ends_the_turn_with_its_own_result_or_with_the_prompts() {
    let f = fixture();
    for (turn, steer) in ["one result", "two results"].into_iter().enumerate() {
        f.send("slow", json!({})).await;
        f.wait("the prompt", |f| f.log("prompt").len() == 2 * turn + 1)
            .await;
        f.send(steer, json!({ "dispatchMode": "steer" })).await;
        f.wait("the end", |f| f.turns_completed() == turn + 1).await;
    }
    assert_eq!(f.launches(), 1);
    assert_eq!(f.log("prompt").len(), 4);
}

#[tokio::test]
async fn a_turn_whose_process_leaves_without_a_result_is_not_complete() {
    let f = fixture();
    // An end without an error, a stop from outside, and a crash.
    for (code, state) in [(0, "interrupted"), (143, "interrupted"), (3, "failed")] {
        f.run(&format!("leave {code}"), json!({})).await;
        assert_eq!(
            f.payloads("turn.completed").last().unwrap()["state"],
            state,
            "exit code {code}"
        );
    }
}

#[tokio::test]
async fn processes_that_cannot_continue_are_replaced_without_losing_the_conversation() {
    let f = fixture();
    f.run("crash", json!({})).await;
    f.run("after", json!({})).await;
    let session = json!(format!("sess-{}", f.log("launch")[0].0));
    let resumed = |f: &Fixture, n: usize| {
        let args = f.log("launch")[n].1["args"].clone();
        let args = args.as_array().unwrap().clone();
        args.iter()
            .position(|a| a == "--resume")
            .map(|i| args[i + 1].clone())
    };
    assert_eq!(f.launches(), 2);
    assert_eq!(resumed(&f, 1), Some(session.clone()));

    // Background work finishes in its own turn, so that process exits with the turn.
    f.run("background", json!({})).await;
    assert!(!f.idle());
    // A login failure is remembered by the process.
    f.run("login", json!({})).await;
    assert!(!f.idle());
    f.run("last", json!({})).await;
    assert_eq!(f.launches(), 4);
    assert_eq!(resumed(&f, 3), Some(session));
}

#[tokio::test]
async fn dropping_the_conversation_stops_its_process() {
    let f = fixture();
    f.run("one", json!({})).await;
    assert!(f.idle());
    let stop = json!({ "type": "thread.session.stop", "commandId": "stop", "threadId": THREAD, "createdAt": now_iso() });
    dispatch_command(f.state.clone(), stop.clone())
        .await
        .unwrap();
    assert!(!f.idle());
    f.wait("exit", |f| f.log("eof").len() == 1).await;

    // Stopping a running turn neither parks its process nor keeps its resume cursor.
    f.send("slow", json!({})).await;
    f.wait("slow prompt", |f| f.log("prompt").len() == 2).await;
    f.wait("slow output", |f| {
        f.payloads("turn.started").len() == 2 && f.trace(0).last().unwrap() == "message:assistant"
    })
    .await;
    let mut stop = stop;
    stop["commandId"] = json!("stop-2");
    dispatch_command(f.state.clone(), stop).await.unwrap();
    f.wait("stopped", |f| f.turns_completed() == 2).await;
    assert!(!f.idle());
    assert!(f.controls("interrupt").is_empty());
    f.run("fresh", json!({})).await;
    let args = f.log("launch").pop().unwrap().1["args"].to_string();
    assert!(!args.contains("--resume"));
}

#[tokio::test]
async fn an_idle_process_ends_after_its_limit_and_its_gateway_token_has_no_turn() {
    let f = fixture();
    f.run("one", json!({})).await;
    let token = f.log("launch")[0].1["token"].as_str().unwrap().to_string();
    let grant = |f: &Fixture| {
        f.state
            .fast_tools_grants
            .lock()
            .unwrap()
            .get(&token)
            .cloned()
    };
    let parked = grant(&f).unwrap();
    assert!(!parked.writable);
    assert_eq!(parked.caller.unwrap().turn_id, None);

    let process = f.state.claude_processes.claim(THREAD).await.unwrap();
    park_for(&f.state, THREAD, process, Duration::from_millis(20));
    f.wait("idle exit", |f| !f.idle() && f.log("eof").len() == 1)
        .await;
    f.wait("grant removal", |f| grant(f).is_none()).await;

    // The next turn resumes; while it runs only its own token exists.
    f.send("slow", json!({})).await;
    f.wait("prompt", |f| f.log("prompt").len() == 2).await;
    let tokens: HashSet<String> = f
        .state
        .fast_tools_grants
        .lock()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    let launched = f.log("launch")[1].1["token"].as_str().unwrap().to_string();
    assert_eq!(tokens, HashSet::from([launched.clone()]));
    let running = f.state.fast_tools_grants.lock().unwrap()[&launched].clone();
    assert!(running.writable && running.caller.unwrap().turn_id.is_some());
    f.interrupt().await;
    f.wait("interrupt", |f| f.turns_completed() == 2).await;
}

#[tokio::test]
async fn an_automation_turn_after_a_restart_resumes_and_publishes_the_same_sequence() {
    let mut f = fixture();
    f.run("one", json!({})).await;
    let session = format!("sess-{}", f.log("launch")[0].0);
    // A restarted server knows only what the database holds.
    f.state = Arc::new(AppState::from_config((*f.state.config).clone()));
    let from = f.events().len();
    f.run("two", json!({ "dispatchOrigin": "automation" }))
        .await;
    let trace = f.trace(from);
    // The session was ready, so it starts as `running` although its process is new.
    assert_eq!(
        start_of(&trace),
        [
            "message:user",
            "turn-start-requested",
            "session:running",
            "session:ready",
            "context-window.configured",
            "session:ready",
            "session:running+turn",
            "turn.started",
        ]
    );
    let requested = f.events()[from..]
        .iter()
        .find(|e| e["type"] == "thread.turn-start-requested")
        .unwrap()["payload"]
        .clone();
    assert_eq!(requested["dispatchOrigin"], "automation");
    let args = f.log("launch")[1].1["args"].to_string();
    assert!(args.contains(&format!("\"--resume\",\"{session}\"")));
}

#[tokio::test]
async fn removing_a_directory_first_ends_the_processes_working_in_it() {
    let f = fixture();
    f.run("one", json!({})).await;
    let processes = &f.state.claude_processes;
    std::fs::create_dir_all(f.root.join("other")).unwrap();
    processes.release_dir(&f.root.join("other")).await;
    assert!(f.idle());
    processes.release_dir(&f.root.join("ws")).await;
    assert!(!f.idle());
    // It returned only after the process was gone.
    assert_eq!(f.log("eof").len(), 1);
}

#[tokio::test]
async fn tasks_and_the_conversation_survive_a_new_process() {
    let f = fixture();
    // What the TypeScript server saved: `threadId` is Saint's own id.
    let cursor = json!({ "threadId": THREAD, "resume": "native-1", "turnCount": 3 });
    f.state
        .db
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .upsert_provider_session_runtime(
            THREAD,
            "claudeAgent",
            None,
            "full-access",
            "running",
            Some(&cursor.to_string()),
            None,
            &now_iso(),
        )
        .unwrap();
    let call =
        |name: &str, input: Value, answer: Value| format!("task {}", json!([name, input, answer]));
    let created = json!({ "task": { "id": "1", "subject": "Build" } });
    let create = json!({ "subject": "Build", "activeForm": "Building" });
    f.send(&call("TaskCreate", create, created), json!({}))
        .await;
    f.wait("task", |f| f.turns_completed() == 1).await;
    let start = json!({ "taskId": "1", "status": "in_progress" });
    // Another runtime mode needs another process.
    f.send(
        &call("TaskUpdate", start, json!({ "success": true })),
        json!({ "runtimeMode": "approval-required" }),
    )
    .await;
    f.wait("update", |f| f.turns_completed() == 2).await;
    let tasks: Vec<Value> = f
        .payloads("turn.tasks.updated")
        .into_iter()
        .map(|payload| payload["tasks"].clone())
        .collect();
    assert_eq!(
        tasks,
        [
            json!([{ "task": "Build", "status": "pending" }]),
            json!([{ "task": "Building", "status": "inProgress" }])
        ]
    );
    let resumed: Vec<bool> = f
        .log("launch")
        .iter()
        .map(|(_, launch)| {
            let args = launch["args"].as_array().unwrap();
            args.windows(2).any(|w| w == ["--resume", "native-1"])
        })
        .collect();
    assert_eq!(resumed, [true, true]);
}

#[tokio::test]
async fn a_tool_row_keeps_what_the_tool_answered() {
    let f = fixture();
    let call = json!(["Bash", { "command": "ls" }, { "stdout": "a.rs" }]);
    f.send(&format!("task {call}"), json!({})).await;
    f.wait("tool", |f| f.turns_completed() == 1).await;
    let started = &f.payloads("tool.started")[0];
    let done = &f.payloads("tool.completed")[0];
    assert_eq!(started["status"], "inProgress");
    assert_eq!(done["status"], "completed");
    assert_eq!(done["detail"], "Bash: ls");
    assert_eq!(done["data"]["toolCallId"], started["data"]["toolCallId"]);
    assert_eq!(done["data"]["result"]["type"], "tool_result");
}

#[tokio::test]
async fn a_background_subagent_reports_how_it_ended() {
    let f = fixture();
    let system = |subtype: &str, mut fields: Value| {
        fields["type"] = json!("system");
        fields["subtype"] = json!(subtype);
        fields
    };
    let launch = json!({ "type": "tool_use", "id": "ag", "name": "Agent",
        "input": { "description": "Look", "prompt": "Find it", "run_in_background": true } });
    let answer = json!({ "type": "tool_result", "tool_use_id": "ag", "content": "launched" });
    let lines = json!([
        { "type": "assistant", "message": { "content": [launch] } },
        system("task_started", json!({ "task_id": "b", "tool_use_id": "ag",
            "subagent_type": "Explore", "description": "Look", "is_backgrounded": true })),
        { "type": "user", "tool_use_result": { "status": "async_launched" },
            "message": { "content": [answer] } },
        system("task_notification", json!({ "task_id": "b", "status": "completed",
            "summary": "Found", "usage": { "total_tokens": 9 } })),
    ]);
    f.send(&format!("emit {lines}"), json!({})).await;
    f.wait("agent", |f| f.turns_completed() == 1).await;
    let ended = &f.payloads("task.completed")[0];
    assert_eq!(ended["toolUseId"], "ag");
    assert_eq!(ended["detail"], "Found");
    let row = &f.payloads("tool.updated")[0];
    assert_eq!(row["data"]["agentStates"]["ag"]["status"], "completed");
    let child = {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.list_thread_messages_json(&format!("subagent:{THREAD}:ag"))
            .unwrap()
    };
    assert_eq!(child[0]["text"], "Find it");
    let types = f.journal_types();
    assert!(types.iter().any(|kind| kind == "task.completed"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_workflow_shows_its_plan_and_where_it_runs() {
    let f = fixture();
    let script = "export const meta = { name: 'audit', phases: [{ title: 'Find' }] }";
    let launch = json!({ "type": "tool_use", "id": "wf", "name": "Workflow",
        "input": { "script": script } });
    let answer = json!({ "type": "tool_result", "tool_use_id": "wf", "content": "launched" });
    let lines = json!([
        { "type": "assistant", "message": { "content": [launch] } },
        { "type": "system", "subtype": "task_started", "task_id": "w", "tool_use_id": "wf",
            "task_type": "local_workflow", "description": "Audit" },
        { "type": "user", "message": { "content": [answer] }, "tool_use_result": {
            "status": "async_launched", "taskId": "w", "runId": "wf_abc123",
            "scriptPath": "/s/audit.js" } },
        { "type": "system", "subtype": "task_notification", "task_id": "w",
            "status": "completed", "summary": "Done" },
    ]);
    f.send(&format!("emit {lines}"), json!({})).await;
    f.wait("workflow", |f| f.turns_completed() == 1).await;
    let started = &f.payloads("task.started")[0];
    assert_eq!(started["workflowPhases"], json!([{ "title": "Find" }]));
    let updated = &f.payloads("task.updated")[0];
    assert_eq!(updated["workflowRunId"], "wf_abc123");
    assert_eq!(updated["workflowScriptPath"], "/s/audit.js");
    assert_eq!(f.payloads("task.completed")[0]["taskId"], "w");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thread_follows_the_branch_its_turn_left() {
    let f = fixture();
    let workspace = f.root.join("ws");
    let git = |args: &[&str]| {
        let ran = std::process::Command::new("git")
            .args(args)
            .current_dir(&workspace)
            .output()
            .unwrap();
        assert!(ran.status.success(), "{ran:?}");
    };
    git(&["init", "-q", "-b", "feature"]);
    let shell = |f: &Fixture| {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.get_thread_shell_json(THREAD).unwrap().unwrap()
    };
    f.run("hello", json!({})).await;
    f.wait("branch", |f| shell(f)["branch"] == "feature").await;
    assert_eq!(shell(&f)["associatedWorktreeBranch"], "feature");
    // The change is seen while the turn still runs.
    git(&["checkout", "-q", "-b", "other"]);
    let changed = json!([{ "type": "system", "subtype": "vcs_state_changed" }]);
    f.send(&format!("emit {changed}"), json!({})).await;
    f.wait("moved", |f| shell(f)["branch"] == "other").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_subagent_continues_in_its_own_thread() {
    let f = fixture();
    let launch = |id: &str, name: &str, input: Value| {
        let call = json!({ "type": "tool_use", "id": id, "name": name, "input": input });
        json!({ "type": "assistant", "message": { "content": [call] } })
    };
    let started = |call: &str| {
        json!({ "type": "system", "subtype": "task_started", "task_id": "b",
            "subagent_type": "Explore", "tool_use_id": call, "is_backgrounded": true })
    };
    let first = json!([
        launch(
            "ag",
            "Agent",
            json!({ "description": "Look", "prompt": "Find it" })
        ),
        started("ag"),
    ]);
    f.run(&format!("emit {first}"), json!({})).await;
    let again = json!([
        launch("sm", "SendMessage", json!({ "to": "b", "message": "Look again" })),
        started("sm"),
        { "type": "assistant", "parent_tool_use_id": "sm",
            "message": { "content": [{ "type": "text", "text": "Found" }] } },
    ]);
    f.run(&format!("emit {again}"), json!({})).await;
    let db = f.state.db.as_ref().unwrap().lock().unwrap();
    let messages = |id: &str| {
        let messages = db.list_thread_messages_json(&format!("subagent:{THREAD}:{id}"));
        let messages = messages.unwrap().into_iter();
        messages.map(|m| m["text"].clone()).collect::<Vec<_>>()
    };
    assert_eq!(messages("ag"), ["Find it", "Look again", "Found"]);
    assert!(messages("sm").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_to_a_cold_conversation_waits_for_an_answer() {
    let f = fixture();
    let settings = json!({ "providers": { "claudeAgent": {
        "binaryPath": f.cli, "confirmColdCacheResume": true } } });
    std::fs::write(&f.state.config.settings_path, settings.to_string()).unwrap();
    let shell = |f: &Fixture| {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.get_thread_shell_json(THREAD).unwrap().unwrap()
    };
    let rest = |f: &Fixture| {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        let (_, cursor) = db.get_provider_session_binding(THREAD).unwrap().unwrap();
        let mut seen = cursor["claudeCache"].clone();
        for at in ["observedAt", "lastResponseAt", "cacheReferenceAt"] {
            seen[at] = json!("2026-01-01T00:00:00.000Z");
        }
        seen["contextTokens"] = json!(150_000);
        db.set_provider_cursor_field(THREAD, "claudeAgent", "claudeCache", &seen)
            .unwrap();
    };
    let answer = |review: Value, decision: &'static str| {
        let state = f.state.clone();
        async move {
            let id = Uuid::new_v4().to_string();
            let command = json!({ "type": "thread.claude-cache.respond", "commandId": id,
                "threadId": THREAD, "reviewId": review["reviewId"],
                "messageId": review["messageId"], "decision": decision, "createdAt": now_iso() });
            dispatch_command(state, command).await.unwrap();
        }
    };
    f.run("one", json!({})).await;
    rest(&f);
    f.send("two", json!({})).await;
    let review = shell(&f)["claudeCacheReview"].clone();
    assert_eq!(review["status"], "pending");
    assert_eq!(review["assessment"]["state"], "unknown");
    assert_eq!(shell(&f)["session"]["status"], "ready");
    assert_eq!(f.log("prompt").len(), 1);
    // Nothing else is sent while the message waits.
    let other = json!({ "type": "thread.turn.start", "commandId": "c", "threadId": THREAD,
        "message": { "messageId": "m", "role": "user", "text": "x", "attachments": [] } });
    assert!(dispatch_command(f.state.clone(), other).await.is_err());
    answer(review, "continue").await;
    f.wait("two", |f| f.turns_completed() == 2).await;
    assert!(shell(&f)["claudeCacheReview"].is_null());

    rest(&f);
    f.send("three", json!({})).await;
    answer(shell(&f)["claudeCacheReview"].clone(), "compact").await;
    f.wait("three", |f| f.turns_completed() == 4).await;
    assert!(shell(&f)["claudeCacheReview"].is_null());
    let sent: Vec<Value> = f.log("prompt").into_iter().map(|(_, text)| text).collect();
    assert_eq!(sent, ["one", "two", "/compact", "three"]);

    rest(&f);
    f.send("four", json!({})).await;
    answer(shell(&f)["claudeCacheReview"].clone(), "cancel").await;
    assert!(shell(&f)["claudeCacheReview"].is_null());
    assert_eq!(f.log("prompt").len(), 4);
}
