//! Claude turns against a fake CLI that speaks stream-json: it logs each launch and every
//! input line, and like Claude Code reports `modelUsage` and cost for the whole process.

use std::{collections::HashSet, os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};

use super::super::*;
use super::*;

const FAKE_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, sys, threading, time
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
def note_token(servers):
    note("token", servers["saint"]["headers"]["Authorization"][7:])
note("launch", {"args": args})
if "--mcp-config" in args:
    note_token(json.load(open(flag("--mcp-config")))["mcpServers"])
turns = 100 if "--resume" in args else 0
if os.path.exists(__file__ + ".expired"):
    out({"type": "result", "subtype": "success", "is_error": True, "result": "Claude Code couldn't start: its sign-in token was still being refreshed, often by another process."})
    os._exit(1)
model = flag("--model")
def result(**extra):
    global turns
    turns += 1
    out({"type": "result", "subtype": "success", "is_error": False, "result": "done", "fast_mode_state": "off",
         "usage": {"input_tokens": 10, "cache_read_input_tokens": 30, "cache_creation_input_tokens": 0, "output_tokens": 5},
         "modelUsage": {"m": {"inputTokens": 10 * turns, "cacheReadInputTokens": 30 * turns, "cacheCreationInputTokens": 0, "outputTokens": 5 * turns, "contextWindow": 200000}},
         "total_cost_usd": 0.5 * turns, **extra})
def work(lines):
    # What an agent does once the test lets it.
    while not os.path.exists(__file__ + ".go"): time.sleep(0.01)
    for value in lines: out(value)
started = tasks = news = ignored = False
for line in sys.stdin:
    msg = json.loads(line)
    if msg["type"] == "control_response":
        note("answer", msg["response"])
        continue
    if msg["type"] == "control_request":
        request = msg["request"]
        kind = request["subtype"]
        if kind == "mcp_set_servers":
            old = os.path.exists(__file__ + ".old")
            if not old: note_token(request["servers"])
            answer = {"subtype": "error", "error": "Unsupported control request subtype"} if old else {"subtype": "success", "response": {"added": ["saint"], "removed": [], "errors": {}}}
            out({"type": "control_response", "response": {"request_id": msg["request_id"], **answer}})
            continue
        note("control", request)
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
    if "Prior session history follows" in text:
        # What was said before asks for nothing.
        text = text.split("\n\n")[-1]
    stuck = "stuck" in text
    if not started:
        started = True
        out({"type": "system", "subtype": "init", "fast_mode_state": "off"})
    if text.split("\n\n")[-1].startswith("unread"):
        # Stopped before Claude looks at it, so its own record does not have it.
        continue
    if "slow" in text or stuck:
        waiting = msg["uuid"]
        out({"type": "assistant", "message": {"id": "slow", "usage": {"input_tokens": 7, "output_tokens": 1}, "content": [{"type": "text", "text": "working"}]}})
        continue
    if "cut off" in text and "<stopped_calls>" not in text:
        # Stopped in the middle of its second command; the first one failed by itself.
        for call in ("done", "open"):
            out({"type": "assistant", "message": {"id": call, "content": [{"type": "tool_use", "id": call, "name": "Bash", "input": {"command": "deploy " + call}}]}})
            if call == "done":
                out({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": call, "is_error": True, "content": "no"}]}})
        continue
    if "read midway" in text:
        # Taken up between two tool calls, once the test lets it.
        out({"type": "command_lifecycle", "command_uuid": msg["uuid"], "state": "queued"})
        both = [waiting, msg["uuid"]]
        def midway(uuid=msg["uuid"]):
            work([{"type": "command_lifecycle", "command_uuid": uuid, "state": "started"},
                  {"type": "assistant", "message": {"id": "mid", "content": [{"type": "text", "text": "got it"}]}}])
            while not os.path.exists(__file__ + ".end"): time.sleep(0.01)
            result(result="got it", user_message_uuids=both)
        threading.Thread(target=midway, daemon=True).start()
        continue
    if "second time" in text and not ignored:
        ignored = True
        out({"type": "command_lifecycle", "command_uuid": msg["uuid"], "state": "queued"})
        continue
    if "one result" in text:
        # Read between two tool calls: one result answers both messages.
        result(result="both", user_message_uuids=[waiting, msg["uuid"]])
        continue
    if "news first" in text:
        # What a resumed process says about a subagent that ended with the one before.
        result(result="", num_turns=0, origin={"kind": "task-notification"})
        out({"type": "assistant", "message": {"id": "late", "content": [{"type": "text", "text": "the answer"}]}})
        result(result="the answer", user_message_uuids=[msg["uuid"]])
        continue
    if "only news" in text:
        result(result="", num_turns=0, origin={"kind": "task-notification"})
        os._exit(0)
    if "agent works" in text:
        out({"type": "system", "subtype": "background_tasks_changed", "tasks": [{"task_id": "b1"}]})
        result(result="launched", user_message_uuids=[msg["uuid"]])
        continue
    if "agent ends" in text:
        # The agent is done before the steer is answered; its news comes last.
        out({"type": "system", "subtype": "background_tasks_changed", "tasks": []})
        out({"type": "assistant", "message": {"id": "st", "content": [{"type": "text", "text": "steered"}]}})
        result(result="steered", user_message_uuids=[msg["uuid"]])
        news = True
        continue
    if "two results" in text:
        result(result="first", user_message_uuids=[waiting])
    if "leave " in text:
        out({"type": "assistant", "message": {"id": "cut", "content": [{"type": "text", "text": "half"}]}})
        os._exit(int(text.split("leave ")[1]))
    if "launch [" in text:
        launched, later = json.loads(text[text.index("["):])
        for value in launched: out(value)
        out({"type": "assistant", "message": {"id": "la", "content": [{"type": "text", "text": "launched"}]}})
        result(result="launched")
        threading.Thread(target=work, args=(later,), daemon=True).start()
        continue
    if "emit [" in text:
        for value in json.loads(text[text.index("["):]): out(value)
        result()
        continue
    if text.startswith("/ask-hook"):
        out({"type": "control_request", "request_id": "h", "request": {"subtype": "hook_callback", "callback_id": "saint-stopped-calls", "input": {"prompt": text}}})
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
if news:
    out({"type": "assistant", "message": {"id": "nw", "content": [{"type": "text", "text": "the agent is done"}]}})
    result(result="the agent is done", origin={"kind": "task-notification"})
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
        // An account folder of its own: that of whoever runs the tests may have rules and hooks.
        json!({ "providers": { provider: { "binaryPath": cli, "configDir": root.join("claude") } } }).to_string(),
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

    /// What a thread's session and its latest turn say, such as `running/running`.
    pub fn state_of(&self, thread_id: &str) -> String {
        let db = self.state.db.as_ref().unwrap().lock().unwrap();
        let shell = db.get_thread_shell_json(thread_id).unwrap();
        let shell = shell.unwrap_or_default();
        let session = shell["session"]["status"].as_str().unwrap_or("none");
        let turn = shell["latestTurn"]["state"].as_str().unwrap_or("none");
        format!("{session}/{turn}")
    }

    pub fn turns_completed(&self) -> usize {
        self.payloads("checkpoint.captured").len()
    }

    /// A turn gives the thread back a moment after its last event.
    fn is_free(&self) -> bool {
        !self.state.turn_runtime.is_occupied(THREAD)
    }

    pub async fn run(&self, text: &str, extra: Value) {
        let done = self.turns_completed();
        self.send(text, extra).await;
        self.wait(text, |f| f.turns_completed() > done && f.is_free())
            .await;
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

    fn answers(&self) -> Vec<Value> {
        let db = self.state.db.as_ref().unwrap().lock().unwrap();
        let messages = db.list_thread_messages_json(THREAD).unwrap().into_iter();
        messages
            .filter(|message| message["role"] == "assistant")
            .map(|message| message["text"].clone())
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
        "mainLoopCostUsd": 0.5,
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

#[test]
fn the_main_chat_and_its_subagents_share_the_cost_of_a_turn() {
    let main_cost = |models: Value, cost: f64| {
        let mut usage = ClaudeUsage::new(false);
        usage.on_assistant(&json!({ "message": { "id": "a", "model": "claude-opus-5-6",
            "usage": { "input_tokens": 1000, "output_tokens": 200 } } }));
        usage.on_result(&json!({ "subtype": "success", "modelUsage": models,
            "usage": { "input_tokens": 1000, "output_tokens": 200 }, "total_cost_usd": cost }));
        let turn = usage.finish_turn();
        assert_eq!(turn["totalCostUsd"], cost);
        turn["mainLoopCostUsd"].as_f64().unwrap()
    };
    let used = |scale: u64, cost: f64| {
        json!({ "inputTokens": 1000 * scale, "outputTokens": 200 * scale, "costUSD": cost })
    };
    // Alone, with a subagent on the same model, and with one on another model.
    assert_eq!(main_cost(json!({ "claude-opus-5-6[1m]": used(1, 0.4) }), 0.4), 0.4);
    assert_eq!(main_cost(json!({ "claude-opus-5-6-20261001": used(4, 0.4) }), 0.4), 0.1);
    let mixed = json!({ "claude-opus-5-6": used(1, 0.3), "claude-sonnet-5-6": used(9, 0.1) });
    assert_eq!(main_cost(mixed, 0.4), 0.3);
    // Without a cost per model, every token counts at one price.
    let unpriced = json!({ "m": { "inputTokens": 2000, "outputTokens": 400 } });
    assert_eq!(main_cost(unpriced, 0.4), 0.2);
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
async fn the_turn_after_a_stop_hears_which_calls_have_an_unknown_outcome() {
    let f = fixture();
    f.send("cut off", json!({})).await;
    f.wait("both calls", |f| f.payloads("tool.started").len() == 2)
        .await;
    f.interrupt().await;
    f.wait("interrupt", |f| f.turns_completed() == 1).await;
    let said = |f: &Fixture| {
        f.log("prompt")
            .pop()
            .unwrap()
            .1
            .as_str()
            .unwrap()
            .to_string()
    };
    // A command stays as it is; the note comes through the prompt hook, and again after it.
    f.run("/ask-hook now", json!({})).await;
    assert_eq!(said(&f), "/ask-hook now");
    f.wait("the hook's answer", |f| f.log("answer").len() == 1).await;
    let told = f.log("answer").remove(0).1["response"]["hookSpecificOutput"].clone();
    assert_eq!(told["hookEventName"], "UserPromptSubmit");
    let told = told["additionalContext"].as_str().unwrap().to_string();
    assert!(told.contains("- Bash: deploy open\n"), "{told}");

    f.run("after", json!({})).await;
    let next = said(&f);
    assert!(
        next.starts_with("<stopped_calls>") && next.ends_with("\n\nafter"),
        "{next}"
    );
    assert!(
        next.contains("- Bash: deploy open\n") && !next.contains("deploy done"),
        "{next}"
    );
    f.run("again", json!({})).await;
    assert_eq!(said(&f), "again");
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
async fn news_of_a_background_task_does_not_answer_the_prompt() {
    let f = fixture();
    f.run("news first", json!({})).await;
    assert_eq!(f.answers(), ["the answer"]);
    assert!(f.idle());
    // A process that only had news left the prompt unanswered.
    f.run("only news", json!({})).await;
    let states = f.payloads("turn.completed");
    assert_eq!(states[0]["state"], "completed");
    assert_eq!(states.last().unwrap()["state"], "interrupted");
}

#[tokio::test]
async fn a_turn_that_waits_for_its_agent_takes_steers_meanwhile() {
    let f = fixture();
    f.send("agent works", json!({ "waitsForTasks": true }))
        .await;
    // Saint asks for the context usage once the answer is in.
    f.wait("the answer", |f| {
        !f.controls("get_context_usage").is_empty()
    })
    .await;
    f.send("agent ends", json!({ "dispatchMode": "steer" }))
        .await;
    f.wait("the end", |f| f.turns_completed() == 1).await;
    assert_eq!(f.log("prompt").len(), 2);
    assert_eq!(f.launches(), 1);
    assert!(!f.trace(0).iter().any(|e| e == "turn-queued"));
    assert_eq!(f.answers(), ["steered", "the agent is done"]);
    assert_eq!(f.payloads("turn.completed")[0]["state"], "completed");
}

const KID: &str = "subagent:t-claude:ag";

/// A prompt that launches a background agent; it does `later` once [`let_work`] is called.
fn launch(later: &Value) -> String {
    let input = json!({ "description": "Look", "prompt": "Find it", "run_in_background": true });
    let call = json!({ "type": "tool_use", "id": "ag", "name": "Agent", "input": input });
    let launched = json!([
        { "type": "assistant", "message": { "content": [call] } },
        { "type": "system", "subtype": "background_tasks_changed", "tasks": [{ "task_id": "b" }] },
        { "type": "system", "subtype": "task_started", "task_id": "b", "tool_use_id": "ag",
            "subagent_type": "Explore", "description": "Look", "is_backgrounded": true },
        { "type": "user", "message": { "content": [
            { "type": "tool_result", "tool_use_id": "ag", "content": "launched" }] } },
    ]);
    format!("launch {}", json!([launched, later]))
}

/// The agent finds something and ends, and Claude reports on it.
fn finds() -> Value {
    json!([
        { "type": "assistant", "parent_tool_use_id": "ag",
            "message": { "content": [{ "type": "text", "text": "Found" }] } },
        { "type": "system", "subtype": "background_tasks_changed", "tasks": [] },
        { "type": "system", "subtype": "task_notification", "task_id": "b", "tool_use_id": "ag",
            "status": "completed" },
        { "type": "system", "subtype": "init" },
        { "type": "assistant", "message": { "id": "nw",
            "content": [{ "type": "text", "text": "the agent is done" }] } },
        { "type": "result", "subtype": "success", "is_error": false,
            "result": "the agent is done", "origin": { "kind": "task-notification" } },
    ])
}

fn let_work(f: &Fixture) {
    std::fs::write(format!("{}.go", f.cli.display()), "").unwrap();
}

fn kid_said(f: &Fixture) -> Vec<Value> {
    let db = f.state.db.as_ref().unwrap().lock().unwrap();
    let messages = db.list_thread_messages_json(KID).unwrap().into_iter();
    messages.map(|m| m["text"].clone()).collect()
}

fn agent_ends(f: &Fixture) -> Vec<Value> {
    let ends = f.payloads("task.completed").into_iter();
    ends.map(|end| end["status"].clone()).collect()
}

/// What an agent that asks Saint hears about the subagent.
async fn kid_status(f: &Fixture) -> Value {
    let caller = crate::agent_gateway::GatewayCaller {
        thread_id: THREAD.into(),
        turn_id: None,
        workspace_write: false,
        background_turn: None,
    };
    let args = json!({ "threadId": KID });
    let read = crate::agent_gateway::call(&f.state, Some(&caller), "saint_read_thread", args);
    let read = read.await.unwrap();
    let thread: Value = serde_json::from_str(read["content"][0]["text"].as_str().unwrap()).unwrap();
    thread["status"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_chat_goes_on_while_an_agent_works_and_claude_reports_on_it() {
    let f = fixture();
    f.run(&launch(&finds()), json!({})).await;
    f.wait("the agent", |f| {
        f.state.turn_runtime.works_in_background(THREAD)
    })
    .await;
    f.run("hello", json!({})).await;
    // Stop ends what Claude itself does.
    f.send("slow", json!({})).await;
    f.wait("slow output", |f| f.answers().len() == 3).await;
    f.interrupt().await;
    f.wait("the stop", |f| f.turns_completed() == 3).await;
    assert_eq!(f.controls("interrupt")[0]["spare_background_tasks"], true);
    assert!(agent_ends(&f).is_empty());
    assert_eq!(kid_status(&f).await, "working");

    let_work(&f);
    f.wait("the report", |f| f.turns_completed() == 4).await;
    assert_eq!(kid_said(&f), ["Find it", "Found"]);
    assert_eq!(agent_ends(&f), ["completed"]);
    assert_eq!(kid_status(&f).await, "idle");
    assert_eq!(
        f.answers(),
        ["launched", "re: hello", "working", "the agent is done"]
    );
    let states: Vec<Value> = f
        .payloads("turn.completed")
        .iter()
        .map(|turn| turn["state"].clone())
        .collect();
    assert_eq!(
        states,
        ["completed", "completed", "interrupted", "completed"]
    );
    assert_eq!(f.launches(), 1);
    assert_eq!(f.log("prompt").len(), 3);
    f.wait("rest", |f| {
        f.idle() && !f.state.turn_runtime.works_in_background(THREAD)
    })
    .await;
    f.run("after", json!({})).await;
    assert_eq!(f.launches(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_stopped_before_claude_read_it_reaches_the_next_turn() {
    let f = fixture();
    let dir = &f.state.config.attachments_dir;
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("shot-1.png"), b"png").unwrap();
    let image = json!({ "type": "image", "id": "shot-1", "name": "shot.png",
        "mimeType": "image/png", "sizeBytes": 3 });
    f.run("hello", json!({})).await;
    for n in 1..=2 {
        let message = json!({ "messageId": format!("lost-{n}"), "role": "user",
            "text": format!("unread {n}"), "attachments": [image] });
        f.send("", json!({ "message": message })).await;
        f.wait("the prompt", |f| f.log("prompt").len() == n + 1).await;
        f.interrupt().await;
        f.wait("the stop", |f| f.turns_completed() == n + 1).await;
    }
    f.run("go on", json!({})).await;
    let prompts = f.log("prompt");
    let said = |n: usize| prompts[n].1.as_str().unwrap().to_string();
    assert_eq!(said(1), "unread 1");
    let last = said(3);
    assert!(last.contains("<message>\nunread 1\n"), "{last}");
    assert!(last.contains("<message>\nunread 2\n"), "{last}");
    assert_eq!(last.matches("shot-1.png").count(), 2, "{last}");
    assert!(last.ends_with("go on"), "{last}");
    // Once it is answered, it is not repeated.
    f.run("thanks", json!({})).await;
    assert_eq!(f.log("prompt")[4].1, "thanks");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_stopped_before_it_got_a_turn_reaches_the_next_one() {
    let f = fixture();
    f.run("hello", json!({})).await;
    // As a stop leaves it that comes before the turn begins.
    let save = |id: &str, text: &str| {
        let at = now_iso();
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.upsert_thread_message_full(
            THREAD, id, None, "user", text, false, None, None, None, "native", None, None, &at, &at,
        )
        .unwrap();
    };
    save("early", "unread early");
    save("queued", "unread queued");
    {
        // The user took this one out of the queue.
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.save_waiting_message(1, THREAD, "queued", "queue").unwrap();
        db.cancel_waiting_messages(THREAD, Some("queued")).unwrap();
    }
    f.run("go on", json!({})).await;
    let last = f.log("prompt").pop().unwrap().1;
    let last = last.as_str().unwrap();
    assert!(last.contains("<message>\nunread early\n"), "{last}");
    assert!(!last.contains("unread queued"), "{last}");
    f.run("thanks", json!({})).await;
    assert_eq!(f.log("prompt").pop().unwrap().1, "thanks");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_needs_the_user_opens_a_turn() {
    let f = fixture();
    let asks = json!([{ "type": "control_request", "request_id": "r1", "request": {
        "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "x",
        "input": { "command": "ls" } } }]);
    let supervised = json!({ "runtimeMode": "approval-required" });
    f.run(&launch(&asks), supervised).await;
    let_work(&f);
    f.wait("the card", |f| f.payloads("approval.requested").len() == 1)
        .await;
    assert_eq!(f.turns_completed(), 1);
    let card = f.payloads("approval.requested")[0]["requestId"].clone();
    let accept = json!({ "type": "thread.approval.respond", "commandId": "yes",
        "threadId": THREAD, "requestId": card, "decision": "accept", "createdAt": now_iso() });
    dispatch_command(f.state.clone(), accept).await.unwrap();
    f.wait("the answer", |f| f.log("answer").len() == 1).await;
    assert_eq!(f.log("answer")[0].1["response"]["behavior"], "allow");
    f.wait("the end", |f| f.turns_completed() == 2).await;
    assert!(agent_ends(&f).is_empty());

    // The agent ends with the process.
    f.wait("rest", |f| f.idle()).await;
    let stop = json!({ "type": "thread.session.stop", "commandId": "stop", "threadId": THREAD,
        "createdAt": now_iso() });
    dispatch_command(f.state.clone(), stop).await.unwrap();
    f.wait("the agent's end", |f| agent_ends(f) == ["stopped"])
        .await;
    // Its thread says so right after the notice.
    for _ in 0..500 {
        if kid_status(&f).await == "interrupted" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(kid_status(&f).await, "interrupted");
    f.wait("no work", |f| {
        !f.state.turn_runtime.works_in_background(THREAD)
    })
    .await;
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

    // Something acts on this turn, so it waits for its background work and the process exits.
    f.run("background", json!({ "dispatchOrigin": "automation" }))
        .await;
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
    // The new conversation knows what the user still sees, each message once.
    let prompt = f.log("prompt").pop().unwrap().1.to_string();
    for said in ["[User]\\none", "[User]\\nslow", "fresh"] {
        assert_eq!(prompt.matches(said).count(), 1, "{said}: {prompt}");
    }
}

/// The text a handoff recorded is as old as the handoff.
#[tokio::test]
async fn a_lost_session_brings_along_what_was_said_after_a_handoff() {
    let f = fixture();
    let handoff = json!({ "sourceProvider": "codex", "targetProvider": "claudeAgent",
        "contextText": "only the old part" });
    emit_activity(&f.state, THREAD, "", "info", "provider.handoff", "Handed off", handoff);
    f.run("after the handoff", json!({})).await;
    f.run("resumed", json!({})).await;
    let stop = json!({ "type": "thread.session.stop", "commandId": "stop", "threadId": THREAD, "createdAt": now_iso() });
    dispatch_command(f.state.clone(), stop).await.unwrap();
    f.run("again", json!({})).await;
    let prompts: Vec<String> = f.log("prompt").into_iter().map(|p| p.1.to_string()).collect();
    assert!(!prompts[1].contains("after the handoff"), "{}", prompts[1]);
    assert!(prompts[2].contains("provider handoff codex -> claudeAgent"), "{}", prompts[2]);
    assert!(prompts[2].contains("after the handoff") && prompts[2].contains("resumed"));
    assert!(!prompts[2].contains("only the old part"));
}

#[tokio::test]
async fn a_turn_whose_answer_was_not_saved_does_not_end_well() {
    let f = fixture();
    let run_sql = |sql: &str| {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.connection().execute_batch(sql).unwrap();
    };
    run_sql(
        "CREATE TEMP TRIGGER disk_full BEFORE INSERT ON projection_thread_messages
         WHEN NEW.role = 'assistant' AND NEW.is_streaming = 0
         BEGIN SELECT RAISE(ABORT, 'disk is full'); END;",
    );
    f.run("one", json!({})).await;
    let ended = f.payloads("turn.completed").pop().unwrap();
    assert_eq!(ended["state"], "failed");
    let reason = ended["errorMessage"].as_str().unwrap();
    assert!(reason.contains("could not save this answer") && reason.contains("disk is full"), "{reason}");
    let turn = || {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.get_latest_turn_json(THREAD).unwrap().unwrap()
    };
    assert_eq!(turn()["state"], "error");
    // The open window still gets the text.
    let answered = |event: &Value| {
        event["type"] == "thread.message-sent"
            && event["payload"]["role"] == "assistant"
            && event["payload"]["streaming"] == false
    };
    assert!(f.events().iter().any(answered));

    // One failure says nothing about the next turn.
    run_sql("DROP TRIGGER disk_full");
    f.run("two", json!({})).await;
    assert_eq!(turn()["state"], "completed");
}

/// The composer attaches the skill a person calls; nobody does that for an agent or automation.
#[tokio::test]
async fn a_skill_called_by_an_agent_or_automation_reaches_the_provider() {
    let f = fixture();
    let last_prompt = || f.log("prompt").pop().unwrap().1.to_string();
    for origin in ["agent", "automation"] {
        f.run(
            "/options where to store it",
            json!({ "dispatchOrigin": origin }),
        )
        .await;
        let prompt = last_prompt();
        assert!(
            prompt.contains("<skill name=\\\"options\\\""),
            "{origin}: {prompt}"
        );
        assert!(prompt.contains("/options where to store it"), "{prompt}");
    }
    for text in [
        "/nothing-by-this-name here",
        "use /options here",
        "/optionsand more",
    ] {
        f.run(text, json!({ "dispatchOrigin": "agent" })).await;
        assert!(!last_prompt().contains("<skill"), "{text}");
    }
    // What a person sends is attached, or left out, by the composer.
    f.run("/options as text", json!({})).await;
    assert!(!last_prompt().contains("<skill"));

    let mut settings = crate::rpc::server_and_provider::load_settings(&f.state);
    settings["skills"] = json!({ "disabled": ["options"] });
    crate::rpc::server_and_provider::save_settings(&f.state, &settings).unwrap();
    f.run(
        "/options switched off",
        json!({ "dispatchOrigin": "agent" }),
    )
    .await;
    assert!(!last_prompt().contains("<skill"));
}

#[tokio::test]
async fn an_edited_message_keeps_its_files() {
    use crate::attachment_cleanup::tests::{state_of, upload};
    let f = fixture();
    let id = format!("att_v2_{}", "a".repeat(32));
    let file = upload(&f.state, &id, THREAD, "2099-01-01T00:00:00.000Z");
    let attachment = json!({ "type": "file", "id": id, "name": "a.txt", "mimeType": "text/plain", "sizeBytes": 1 });
    let message = json!({ "messageId": "m", "role": "user", "text": "read @a.md and $lint",
        "attachments": [attachment], "skills": [{ "name": "lint" }, { "name": "gone" }],
        "mentions": [{ "name": "a.md", "path": "a.md" }] });
    f.run("", json!({ "message": message })).await;

    let edit = |text: &str| {
        let command = json!({ "type": "thread.message.edit-and-resend", "commandId": Uuid::new_v4().to_string(),
            "threadId": THREAD, "messageId": "m", "text": text, "runtimeMode": "full-access",
            "interactionMode": "default", "createdAt": now_iso() });
        dispatch_command(f.state.clone(), command)
    };
    let stored = || {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.thread_message_json(THREAD, "m").unwrap().unwrap()
    };
    edit("only $lint now").await.unwrap();
    f.wait("the edited turn", |f| f.turns_completed() == 2).await;
    let message = stored();
    assert_eq!(message["text"], "only $lint now");
    assert_eq!(message["attachments"][0]["id"], json!(id));
    assert_eq!(message["skills"], json!([{ "name": "lint" }]));
    assert!(message["mentions"].as_array().is_none_or(Vec::is_empty), "{message}");
    let prompt = f.log("prompt").pop().unwrap().1.to_string();
    assert!(prompt.contains(file.to_str().unwrap()), "{prompt}");
    assert_eq!(prompt.matches("only $lint now").count(), 1, "{prompt}");
    // The cleanup after an edit runs in the background.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(file.exists());
    assert_eq!(state_of(&f.state, &id), "claimed");

    // A file that is gone refuses the edit, and nothing is lost.
    std::fs::remove_file(&file).unwrap();
    let error = edit("third").await.unwrap_err();
    assert!(error.message.contains("could not be found"), "{}", error.message);
    assert_eq!(stored()["text"], "only $lint now");
}

#[tokio::test]
async fn a_claude_that_cannot_add_mcp_servers_later_gets_them_when_it_starts() {
    let f = fixture();
    f.run("one", json!({})).await;
    let with_file = |f: &Fixture| -> Vec<bool> {
        let launches = f.log("launch").into_iter();
        launches
            .map(|(_, launch)| launch["args"].to_string().contains("--mcp-config"))
            .collect()
    };
    assert_eq!(with_file(&f), [false]);
    assert_eq!(f.log("token").len(), 1);

    let f = fixture();
    std::fs::write(f.cli.with_extension("old"), "").unwrap();
    f.run("one", json!({})).await;
    f.run("two", json!({})).await;
    assert_eq!(with_file(&f), [false, true]);
    assert_eq!(f.log("token").len(), 1);
    assert_eq!(f.log("prompt").len(), 2);
    assert_eq!(f.payloads("turn.completed").len(), 2);
}

#[tokio::test]
async fn an_idle_process_ends_after_its_limit_and_its_gateway_token_has_no_turn() {
    let f = fixture();
    f.run("one", json!({})).await;
    let token = f.log("token")[0].1.as_str().unwrap().to_string();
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
    let launched = f.log("token")[1].1.as_str().unwrap().to_string();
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
async fn a_subagent_resumed_after_a_restart_continues_in_its_own_thread() {
    let mut f = fixture();
    let call = |id: &str, name: &str, input: Value| {
        let call = json!({ "type": "tool_use", "id": id, "name": name, "input": input });
        json!({ "type": "assistant", "message": { "content": [call] } })
    };
    let task = |subtype: &str, call: &str, status: Value| {
        json!({ "type": "system", "subtype": subtype, "task_id": "b", "status": status,
            "subagent_type": "Explore", "tool_use_id": call, "is_backgrounded": true })
    };
    let first = json!([
        call(
            "ag",
            "Agent",
            json!({ "description": "Look", "prompt": "Find it" })
        ),
        { "type": "system", "subtype": "background_tasks_changed", "tasks": [{ "task_id": "b" }] },
        task("task_started", "ag", Value::Null),
    ]);
    f.run(&format!("emit {first}"), json!({})).await;
    // The user stops the subagent, then the server restarts.
    let kid = format!("subagent:{THREAD}:ag");
    let stop = json!({ "type": "thread.turn.interrupt", "commandId": "stop-kid",
        "threadId": kid, "createdAt": now_iso() });
    dispatch_command(f.state.clone(), stop).await.unwrap();
    f.state = Arc::new(AppState::from_config((*f.state.config).clone()));

    // Claude names the first call in what the subagent does, and the new one in its task.
    let again = json!([
        call("sm", "SendMessage", json!({ "to": "b", "message": "Look again" })),
        task("task_started", "sm", Value::Null),
        { "type": "assistant", "parent_tool_use_id": "ag",
            "message": { "content": [{ "type": "text", "text": "Found" }] } },
        task("task_notification", "sm", json!("completed")),
    ]);
    f.run(&format!("emit {again}"), json!({})).await;
    let statuses: Vec<Value> = replay_events(&f.state, 0, Some(&kid))
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["type"] == "thread.session-set")
        .map(|event| event["payload"]["session"]["status"].clone())
        .collect();
    // The restart came before Claude confirmed the stop.
    assert_eq!(statuses, ["running", "running", "ready"]);
    let db = f.state.db.as_ref().unwrap().lock().unwrap();
    let messages = db.list_thread_messages_json(&kid).unwrap().into_iter();
    let texts: Vec<Value> = messages.map(|m| m["text"].clone()).collect();
    assert_eq!(texts, ["Find it", "Look again", "Found"]);
    let split = format!("subagent:{THREAD}:task:b");
    assert!(db.get_thread_shell_json(&split).unwrap().is_none());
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
    f.wait("two", |f| f.turns_completed() == 2 && f.is_free())
        .await;
    assert!(shell(&f)["claudeCacheReview"].is_null());

    rest(&f);
    f.send("three", json!({})).await;
    answer(shell(&f)["claudeCacheReview"].clone(), "compact").await;
    f.wait("three", |f| f.turns_completed() == 4 && f.is_free())
        .await;
    assert!(shell(&f)["claudeCacheReview"].is_null());
    let sent: Vec<Value> = f.log("prompt").into_iter().map(|(_, text)| text).collect();
    assert_eq!(sent, ["one", "two", "/compact", "three"]);

    rest(&f);
    f.send("four", json!({})).await;
    answer(shell(&f)["claudeCacheReview"].clone(), "cancel").await;
    assert!(shell(&f)["claudeCacheReview"].is_null());
    assert_eq!(f.log("prompt").len(), 4);
}

#[tokio::test]
async fn an_expired_login_ends_the_turn_with_its_code_and_keeps_the_conversation() {
    let f = fixture();
    f.run("hello", json!({})).await;
    let session = json!(format!("sess-{}", f.log("launch")[0].0));
    f.state.claude_processes.retire_and_wait(THREAD).await;
    let expired = PathBuf::from(format!("{}.expired", f.cli.display()));
    std::fs::write(&expired, "").unwrap();
    f.run("again", json!({})).await;
    let launches = f.log("launch");
    assert_eq!(launches.len(), 3, "one more start, then the turn ends");
    let failed = f.payloads("turn.completed").pop().unwrap();
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["errorCode"], "login_expired");
    assert_eq!(failed["errorMessage"], claude_login::MESSAGE);
    let error = f.payloads("runtime.error").pop().unwrap();
    assert_eq!(error["errorCode"], "login_expired");
    // After a new login the same conversation goes on.
    std::fs::remove_file(&expired).unwrap();
    f.run("continue", json!({})).await;
    for (_, launch) in &f.log("launch")[1..] {
        let args = launch["args"].as_array().unwrap();
        let at = args.iter().position(|a| a == "--resume").unwrap();
        assert_eq!(args[at + 1], session);
    }
    assert_eq!(
        f.payloads("turn.completed").pop().unwrap()["state"],
        "completed"
    );
}

/// The messages that waited when the server ended are all sent, also when the first one has to be
/// reviewed; one that cannot be sent goes with the next message.
#[tokio::test(flavor = "multi_thread")]
async fn messages_that_waited_for_a_restart_wait_behind_a_review() {
    let mut f = fixture();
    let settings = json!({ "providers": { "claudeAgent": {
        "binaryPath": f.cli, "confirmColdCacheResume": true } } });
    std::fs::write(&f.state.config.settings_path, settings.to_string()).unwrap();
    fn review(f: &Fixture) -> Value {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        let shell = db.get_thread_shell_json(THREAD).unwrap().unwrap();
        shell["claudeCacheReview"].clone()
    }
    async fn answer(f: &Fixture, decision: &str) {
        let review = review(f);
        let command = json!({ "type": "thread.claude-cache.respond", "threadId": THREAD,
            "commandId": Uuid::new_v4().to_string(), "reviewId": review["reviewId"],
            "messageId": review["messageId"], "decision": decision, "createdAt": now_iso() });
        dispatch_command(f.state.clone(), command).await.unwrap();
    }
    f.run("one", json!({})).await;
    assert!(f.state.turn_runtime.occupy(THREAD, "busy"));
    for text in ["two", "three", "four"] {
        f.send(text, json!({ "dispatchMode": "queue" })).await;
    }
    {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        let (_, cursor) = db.get_provider_session_binding(THREAD).unwrap().unwrap();
        let mut seen = cursor["claudeCache"].clone();
        for at in ["observedAt", "lastResponseAt", "cacheReferenceAt"] {
            seen[at] = json!("2026-01-01T00:00:00.000Z");
        }
        seen["contextTokens"] = json!(150_000);
        db.set_provider_cursor_field(THREAD, "claudeAgent", "claudeCache", &seen)
            .unwrap();
    }
    f.state = Arc::new(AppState::from_config((*f.state.config).clone()));
    startup_recovery::send_waiting_messages(&f.state).await;
    let first = review(&f);
    assert_eq!(first["status"], "pending");
    assert_eq!(f.state.turn_runtime.queued_turn_count(THREAD).await, 2);

    // Without the first message the next one meets the same cold cache.
    answer(&f, "cancel").await;
    f.wait("the next review", |f| {
        let next = review(f);
        next.is_object() && next["reviewId"] != first["reviewId"]
    })
    .await;
    assert_ne!(review(&f)["messageId"], first["messageId"]);
    // The compaction ends without the last message slipping in before the reviewed one.
    answer(&f, "compact").await;
    f.wait("both", |f| {
        f.log("prompt").len() == 4 && f.turns_completed() == 4
    })
    .await;
    let sent: Vec<Value> = f.log("prompt").into_iter().map(|(_, text)| text).collect();
    assert_eq!(sent[1], "/compact");
    assert!(
        sent[2].to_string().contains("three") && sent[3].to_string().contains("four"),
        "{sent:?}"
    );
    assert!(review(&f).is_null());

    // Its plan is gone, so this one is refused at the start.
    f.wait("a free thread", Fixture::is_free).await;
    assert!(f.state.turn_runtime.occupy(THREAD, "busy"));
    f.send("five", json!({ "dispatchMode": "queue" })).await;
    {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        let sql = "UPDATE orchestration_events SET payload_json = json_set(payload_json, '$.sourceProposedPlan', json(?1)) WHERE event_type = 'thread.turn-queued' AND sequence = (SELECT MAX(sequence) FROM orchestration_events WHERE event_type = 'thread.turn-queued')";
        let gone = json!({ "threadId": THREAD, "planId": "gone" }).to_string();
        assert_eq!(db.connection().execute(sql, [gone]).unwrap(), 1);
    }
    f.state = Arc::new(AppState::from_config((*f.state.config).clone()));
    startup_recovery::send_waiting_messages(&f.state).await;
    let told = f.payloads("runtime.error").pop().unwrap();
    assert!(
        told["message"].as_str().unwrap().contains("was not sent"),
        "{told}"
    );
    f.send("six", json!({})).await;
    f.wait("six", |f| f.log("prompt").len() == 5).await;
    let last = f.log("prompt").pop().unwrap().1.to_string();
    assert!(last.contains("five") && last.contains("six"), "{last}");
}

/// A subagent that goes on after the answer keeps the files and connectors, and only these.
#[tokio::test]
async fn background_tasks_keep_their_write_access_until_the_last_one_ends() {
    let f = fixture();
    f.use_hub(&f.root.join("ws"));
    let launch = json!([
        [{ "type": "system", "subtype": "background_tasks_changed", "tasks": [{ "task_id": "b" }] }],
        [{ "type": "system", "subtype": "background_tasks_changed", "tasks": [] }],
    ]);
    f.run(&format!("launch {launch}"), json!({})).await;
    f.wait("idle", Fixture::idle).await;
    let token = f.log("token")[0].1.as_str().unwrap().to_string();
    let grant = || f.state.fast_tools_grants.lock().unwrap()[&token].clone();
    let caller = grant().caller.unwrap();
    assert!(grant().writable && caller.workspace_write && caller.turn_id.is_none());
    let call = |name: &'static str, args: Value| {
        let (state, caller) = (f.state.clone(), caller.clone());
        async move {
            let result = crate::agent_gateway::call(&state, Some(&caller), name, args).await;
            let result = result.unwrap();
            result["isError"] == true
        }
    };
    assert!(
        !call(
            "saint_write_file",
            json!({ "path": "late.txt", "content": "x" })
        )
        .await
    );
    assert!(
        call(
            "saint_set_thread_title",
            json!({ "threadId": THREAD, "title": "x" })
        )
        .await
    );

    std::fs::write(format!("{}.go", f.cli.display()), "").unwrap();
    f.wait("the end of the task", |_| !grant().writable).await;
    let caller = grant().caller.unwrap();
    assert!(!caller.workspace_write && caller.background_turn.is_none());
}
