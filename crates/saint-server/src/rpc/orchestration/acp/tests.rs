//! ACP turns against a fake agent. It logs its launch, every request and every answer it gets.
//! `$FAKE` holds what it offers; the prompt may carry `steps [...]`, the messages it sends
//! before it finishes: a request waits for its answer, `null` waits forever.

use serde_json::{json, Value};

use super::super::{
    claude_live::tests::{provider_fixture, Fixture, THREAD},
    dispatch_command, now_iso,
};

const FAKE_AGENT: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
offer = json.loads(os.environ.get("FAKE", "{}"))
log = open(__file__ + ".log", "a")
def note(kind, value):
    log.write(json.dumps([kind, os.getpid(), value]) + "\n"); log.flush()
def out(value):
    print(json.dumps({"jsonrpc": "2.0", **value}), flush=True)
def read():
    line = sys.stdin.readline()
    if not line: sys.exit(0)
    return json.loads(line)
note("launch", {"args": sys.argv[1:], "env": os.environ.get("NO_BROWSER")})
config = offer.get("configOptions", [])
signed_in = not offer.get("signIn")
while True:
    msg = read()
    method, params = msg.get("method"), msg.get("params", {})
    note(method or "answer", params if method else msg.get("result", msg.get("error")))
    if "id" not in msg or not method: continue
    result, error = {}, None
    if method == "initialize":
        if offer.get("silent"): sys.exit("no acp here")
        result = {"protocolVersion": 1, "authMethods": [{"id": i} for i in offer.get("auth", [])],
                  "agentCapabilities": {"loadSession": True, "sessionCapabilities": offer.get("sessions", {})}}
    elif method == "authenticate": signed_in = True
    elif method.startswith("session/new") or method in ("session/load", "session/resume"):
        if not signed_in: error = {"code": -32000, "message": "Authentication required"}
        elif offer.get("lost") and method != "session/new": error = {"code": -32002, "message": "no such session"}
        else:
            if method == "session/load":
                out({"method": "session/update", "params": {"update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "old"}}}})
            result = {"sessionId": params.get("sessionId", offer.get("session", "s1")), "modes": offer.get("modes"), "models": offer.get("models"), "configOptions": config}
    elif method == "session/set_config_option":
        for option in config:
            if option["id"] == params["configId"]: option["currentValue"] = params["value"]
        result = {"configOptions": config}
    elif method == "session/prompt":
        text = next(block["text"] for block in params["prompt"] if block["type"] == "text")
        steps = json.loads(text[text.index("steps [") + 6:]) if "steps [" in text else []
        stopped = False
        for number, step in enumerate(steps):
            if step is None:
                while not stopped:
                    got = read()
                    note(got.get("method") or "answer", got.get("params", got.get("result")))
                    stopped = got.get("method") == "session/cancel"
                break
            if "write" in step:
                path = os.path.join(os.environ["HOME"], step["write"])
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "a") as file: file.write(step["text"])
                time.sleep(step.get("wait", 0))
            elif "sessionUpdate" in step:
                out({"method": "session/update", "params": {"update": step}})
            elif step.get("notify"): out(step)
            else:
                out({"id": number, **step})
                got = read()
                note("answer", got.get("result", got.get("error")))
        result = {"stopReason": "cancelled" if stopped else offer.get("stop", "end_turn"), **offer.get("result", {})}
    out({"id": msg["id"], "error": error} if error else {"id": msg["id"], "result": result})
"#;

fn agent(model: &str, runtime_mode: &str, offer: Value) -> Fixture {
    let f = provider_fixture("antigravity", model, FAKE_AGENT, runtime_mode);
    let path = &f.state.config.settings_path;
    let mut settings: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    settings["providerInstances"]["antigravity"] = json!({
        "driver": "antigravity",
        "environment": [
            { "name": "FAKE", "value": offer.to_string() },
            { "name": "SAINT_ANTIGRAVITY_TURN_IDLE_TIMEOUT_MS", "value": "300" },
        ],
    });
    std::fs::write(path, settings.to_string()).unwrap();
    f
}

fn steps(steps: Value) -> String {
    format!("steps {steps}")
}

fn said(words: &str) -> Value {
    json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": words } })
}

fn sent(f: &Fixture, method: &str) -> Vec<Value> {
    f.log(method).into_iter().map(|entry| entry.1).collect()
}

fn answers(f: &Fixture) -> Vec<Value> {
    sent(f, "answer")
}

/// Runs a turn to its end, which may be a failure.
async fn run(f: &Fixture, text: &str, extra: Value) -> Value {
    let before = f.payloads("turn.completed").len();
    f.send(text, extra).await;
    f.wait(text, |f| f.payloads("turn.completed").len() > before)
        .await;
    f.payloads("turn.completed").pop().unwrap()
}

fn plan() -> Value {
    json!({ "interactionMode": "plan" })
}

fn plans(f: &Fixture) -> Vec<String> {
    let db = f.state.db.as_ref().unwrap().lock().unwrap();
    let plans = db.list_thread_proposed_plans_json(THREAD).unwrap();
    let text = |plan: &Value| plan["planMarkdown"].as_str().unwrap().to_string();
    plans.iter().map(text).collect()
}

fn last_error(f: &Fixture) -> String {
    let turn = f.payloads("turn.completed").pop().unwrap();
    turn["errorMessage"].as_str().unwrap_or_default().into()
}

fn select(id: &str, values: &[&str]) -> Value {
    let entries: Vec<Value> = values
        .iter()
        .map(|value| json!({ "value": value, "name": value }))
        .collect();
    json!({ "id": id, "name": id, "category": id, "type": "select", "currentValue": values[0], "options": entries })
}

fn permission(kind: &str, input: Value) -> Value {
    json!({ "method": "session/request_permission", "params": {
        "toolCall": { "toolCallId": "t", "kind": kind, "title": "Run it", "rawInput": input },
        "options": [
            { "kind": "allow_always", "optionId": "always" },
            { "kind": "allow_once", "optionId": "once" },
            { "kind": "reject_once", "optionId": "no" },
        ] } })
}

fn outcome(id: &str) -> Value {
    json!({ "outcome": { "outcome": "selected", "optionId": id } })
}

fn modes(ids: &[&str]) -> Value {
    let all: Vec<Value> = ids
        .iter()
        .map(|id| json!({ "id": id, "name": id }))
        .collect();
    json!({ "currentModeId": ids[0], "availableModes": all })
}

#[tokio::test]
async fn a_plan_written_to_a_file_becomes_the_plan() {
    let f = agent(
        "auto",
        "full-access",
        json!({ "modes": modes(&["default", "plan"]) }),
    );
    let write = json!({ "sessionUpdate": "tool_call", "toolCallId": "w", "title": "Write",
        "kind": "edit", "status": "completed",
        "rawInput": { "Path": "/tmp/implementation_plan.md", "Content": "# Do it" } });
    let turn = run(
        &f,
        &steps(json!([
            said("thinking"),
            write,
            permission("edit", json!({}))
        ])),
        plan(),
    )
    .await;
    assert_eq!(turn["state"], "completed");
    assert_eq!(plans(&f), ["# Do it"]);
    // A planning turn may not change anything.
    assert_eq!(answers(&f), [outcome("no")]);
    let prompt = sent(&f, "session/prompt")[0]["prompt"][0]["text"].to_string();
    assert!(prompt.contains("Saint Antigravity plan mode is active."));
    // The next turn works again, in the same session.
    run(&f, "go", json!({ "interactionMode": "default" })).await;
    assert_eq!(sent(&f, "session/load")[0]["sessionId"], "s1");
}

#[tokio::test]
async fn requests_reach_the_user_and_unknown_ones_are_refused() {
    let offer = json!({ "sessions": { "resume": {} }, "modes": modes(&["auto", "default"]) });
    let f = agent("auto", "approval-required", offer);
    let asked = steps(json!([
        permission("execute", json!({ "command": "rm x" })),
        { "method": "elicitation/create", "params": { "mode": "form", "message": "Which?",
            "requestedSchema": { "properties": { "q": { "type": "string", "enum": ["A", "B"] } } } } },
        { "sessionUpdate": "tool_call", "toolCallId": "s", "title": "update_steps", "status": "completed",
            "rawInput": { "steps": [{ "title": "x", "status": "completed" }] } },
        { "method": "terminal/create", "params": {} },
        said("done"),
    ]));
    f.send(&asked, json!({})).await;
    f.wait("approval", |f| f.payloads("approval.requested").len() == 1)
        .await;
    let respond = |command: Value| {
        let mut full = json!({ "commandId": uuid::Uuid::new_v4().to_string(), "threadId": THREAD, "createdAt": now_iso() });
        full.as_object_mut()
            .unwrap()
            .extend(command.as_object().unwrap().clone());
        dispatch_command(f.state.clone(), full)
    };
    let card = f.payloads("approval.requested").remove(0);
    assert_eq!(card["detail"], "rm x");
    respond(json!({ "type": "thread.approval.respond", "requestId": card["requestId"], "decision": "accept" }))
        .await
        .unwrap();
    f.wait("question", |f| {
        f.payloads("user-input.requested").len() == 1
    })
    .await;
    let card = f.payloads("user-input.requested").remove(0);
    respond(json!({ "type": "thread.user-input.respond", "requestId": card["requestId"], "answers": { "q": "B" } }))
        .await
        .unwrap();
    f.wait("end", |f| f.turns_completed() == 1).await;
    let answers = answers(&f);
    assert_eq!(answers[0], outcome("once"));
    assert_eq!(
        answers[1],
        json!({ "action": "accept", "content": { "q": "B" } })
    );
    assert_eq!(answers[2]["code"], -32601);
    assert_eq!(
        f.payloads("turn.tasks.updated"),
        [json!({ "tasks": [{ "task": "x", "status": "completed" }] })]
    );
    assert_eq!(sent(&f, "session/set_mode")[0]["modeId"], "default");
    assert_eq!(sent(&f, "launch")[0]["env"], "true");
    assert_eq!(sent(&f, "launch")[0]["args"], json!(["acp"]));

    run(&f, "again", json!({})).await;
    assert_eq!(sent(&f, "session/resume")[0]["sessionId"], "s1");
}

#[tokio::test]
async fn antigravity_never_plans_without_its_plan_mode() {
    let f = agent(
        "auto",
        "full-access",
        json!({ "modes": modes(&["default"]) }),
    );
    let turn = run(&f, "plan it", plan()).await;
    assert_ne!(turn["state"], "completed");
    assert!(last_error(&f).contains("offers no session mode for planning"));
    assert!(sent(&f, "session/prompt").is_empty());

    let f = agent(
        "auto",
        "full-access",
        json!({ "modes": modes(&["default", "plan"]) }),
    );
    run(
        &f,
        &steps(json!([said("1. Read"), said("\n2. Write")])),
        plan(),
    )
    .await;
    assert_eq!(sent(&f, "session/set_mode")[0]["modeId"], "plan");
    assert_eq!(plans(&f), ["1. Read\n2. Write"]);

    // Print mode would run without asking.
    let f = agent("auto", "approval-required", json!({ "silent": true }));
    run(&f, "go", json!({})).await;
    assert!(last_error(&f).contains("no acp here"));
    assert_eq!(sent(&f, "launch").len(), 1);
}

/// `agy` 1.6 lists plain models as an option and one model per effort beside it.
#[tokio::test]
async fn antigravity_takes_the_effort_from_the_model_name() {
    let offer = || {
        json!({ "modes": { "currentModeId": "default", "availableModes": [{ "id": "default" }] },
            "models": { "availableModels": [{ "modelId": "gemini-4-high", "name": "Gemini 4 (High)" }] },
            "configOptions": [
                { "id": "model", "category": "model", "type": "select", "currentValue": "x",
                    "options": [{ "value": "gemini-4", "name": "Gemini 4" }] },
                select("thought_level", &["medium", "high"]),
            ] })
    };
    let f = agent("Gemini 4 (High)", "full-access", offer());
    run(&f, "go", json!({})).await;
    let set: Vec<Value> = sent(&f, "session/set_config_option");
    assert_eq!(set[0]["value"], "gemini-4");
    assert_eq!(set[1]["value"], "high");

    let f = agent("gemini-4-high", "full-access", offer());
    run(&f, "go", json!({})).await;
    assert_eq!(sent(&f, "session/set_model")[0]["modelId"], "gemini-4-high");
    assert!(sent(&f, "session/set_config_option").is_empty());

    let f = agent("Other", "full-access", offer());
    run(&f, "go", json!({})).await;
    assert!(last_error(&f).contains("does not offer the model \"Other\""));
}

#[tokio::test]
async fn a_silent_agent_is_timed_out() {
    let f = agent("auto", "full-access", json!({}));
    let turn = run(&f, &steps(json!([said("hm"), null])), json!({})).await;
    assert_ne!(turn["state"], "completed");
    assert!(last_error(&f).contains("Antigravity stopped responding"));
    assert_eq!(sent(&f, "session/cancel").len(), 1);
}

#[tokio::test]
async fn a_lost_session_is_not_replaced_and_sign_in_happens_on_demand() {
    let f = agent(
        "auto",
        "full-access",
        json!({ "auth": ["oauth-personal"], "signIn": true, "lost": true }),
    );
    run(
        &f,
        &steps(json!([permission("execute", json!({})), said("ok")])),
        json!({}),
    )
    .await;
    assert_eq!(answers(&f), [outcome("once")]);
    assert_eq!(sent(&f, "authenticate").len(), 1);
    assert_eq!(sent(&f, "session/new").len(), 2);
    run(&f, "more", json!({})).await;
    assert!(last_error(&f).contains("could not resume"));
    assert_eq!(sent(&f, "session/new").len(), 2);
    assert_eq!(sent(&f, "session/prompt").len(), 1);
}

#[tokio::test]
async fn saints_own_commands_never_reach_the_model() {
    let f = agent("auto", "full-access", json!({}));
    run(&f, "/usage now", json!({})).await;
    assert!(last_error(&f).starts_with("Saint handles /usage in the app"));
    assert!(sent(&f, "launch").is_empty());

    let refused = |prompt: &str, print| super::refused_command(prompt, print).is_some();
    assert!(refused(" /CREDITS", true) && refused("/help", false));
    assert!(!refused("/help", true));
    for prompt in ["why /usage", "/usages", "/ usage", "/", ""] {
        assert!(!refused(prompt, false), "{prompt}");
    }
}

#[tokio::test]
async fn an_interrupt_tells_the_agent_to_stop() {
    let f = agent("auto", "full-access", json!({}));
    f.send(&steps(json!([said("working"), null])), json!({}))
        .await;
    f.wait("text", |f| f.log("session/prompt").len() == 1).await;
    dispatch_command(
        f.state.clone(),
        json!({ "type": "thread.turn.interrupt", "commandId": "stop", "threadId": THREAD, "createdAt": now_iso() }),
    )
    .await
    .unwrap();
    f.wait("cancel", |f| f.log("session/cancel").len() == 1)
        .await;
    f.wait("end", |f| !f.payloads("turn.completed").is_empty())
        .await;
    assert_ne!(f.payloads("turn.completed")[0]["state"], "completed");
}

#[tokio::test]
async fn a_message_or_command_after_a_stop_names_the_cut_off_call() {
    let f = agent("auto", "full-access", json!({}));
    let call = json!({ "sessionUpdate": "tool_call", "toolCallId": "c1", "kind": "execute",
        "title": "Run", "status": "in_progress", "rawInput": { "command": "deploy it" } });
    f.send(&steps(json!([call, null])), json!({})).await;
    f.wait("the call", |f| !f.payloads("tool.updated").is_empty())
        .await;
    dispatch_command(
        f.state.clone(),
        json!({ "type": "thread.turn.interrupt", "commandId": "stop", "threadId": THREAD, "createdAt": now_iso() }),
    )
    .await
    .unwrap();
    f.wait("end", |f| f.turns_completed() == 1).await;

    f.run("/plan-it now", json!({})).await;
    f.run("go on", json!({})).await;
    f.run("and on", json!({})).await;
    let prompts = sent(&f, "session/prompt");
    let texts = |at: usize| -> Vec<String> {
        let blocks = prompts[at]["prompt"].as_array().unwrap().iter();
        blocks.map(|block| block["text"].as_str().unwrap().to_string()).collect()
    };
    assert_eq!(texts(1)[0], "/plan-it now");
    for note in [&texts(1)[1], &texts(2)[0]] {
        assert!(note.contains("<stopped_calls>") && note.contains(": deploy it\n"), "{note}");
    }
    assert!(texts(2)[0].ends_with("go on"));
    assert!(!texts(3)[0].contains("<stopped_calls>"));
}

#[tokio::test]
async fn a_subagent_works_in_a_thread_of_its_own() {
    let f = agent("auto", "full-access", json!({ "session": "aa" }));
    let home = f.state.config.settings_path.parent().unwrap().join("home");
    std::fs::create_dir_all(home.join(".gemini/antigravity-cli/brain/aa")).unwrap();
    let path = &f.state.config.settings_path;
    let mut settings: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let variables = &mut settings["providerInstances"]["antigravity"]["environment"];
    let variables = variables.as_array_mut().unwrap();
    variables.push(json!({ "name": "HOME", "value": home }));
    std::fs::write(path, settings.to_string()).unwrap();

    let brain = ".gemini/antigravity-cli/brain";
    let lines =
        |lines: &[Value]| -> String { lines.iter().map(|line| format!("{line}\n")).collect() };
    let start = |status: &str| {
        json!({ "sessionUpdate": if status == "completed" { "tool_call_update" } else { "tool_call" },
            "toolCallId": "call_1", "status": status, "kind": "other", "title": "Run invoke_subagent",
            "rawInput": { "Role": "Reader", "Prompt": "Read it" } })
    };
    let first = lines(&[
        json!({ "step_index": 0, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE",
            "content": "<SYSTEM_MESSAGE>\n[Message] sender=aa content=Read it\nnow\n</SYSTEM_MESSAGE>" }),
        json!({ "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "thinking": "Which file?", "content": "I will read it.",
            "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "cat a" } }] }),
    ]);
    // It waits for a command in the background, which wakes it.
    let waits = lines(&[
        json!({ "step_index": 2, "source": "MODEL", "type": "GENERIC", "status": "RUNNING",
            "content": "Created At: x\nTool is running as a background task with task id: bb/task-2\nTask Description: cat a" }),
        json!({ "step_index": 3, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "content": "Waiting for it." }),
    ]);
    let second = lines(&[
        json!({ "step_index": 4, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE",
            "content": "<SYSTEM_MESSAGE>\n[Message] sender=bb/task-2 content=Task id \"bb/task-2\" finished with result:\nCommand exited with code 1.\n</SYSTEM_MESSAGE>" }),
        json!({ "step_index": 5, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "cat b" } }] }),
        json!({ "step_index": 6, "source": "MODEL", "type": "GENERIC", "status": "ERROR",
            "content": "Created At: x\nCompleted At: y\nno such file" }),
        json!({ "step_index": 7, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "tool_calls": [{ "name": "send_message", "args": { "Message": "It is gone.", "Recipient": "aa" } }] }),
        json!({ "step_index": 8, "source": "MODEL", "type": "GENERIC", "status": "DONE", "content": "Message sent" }),
    ]);
    // A step tried again after the report is no more work.
    let third = lines(&[
        json!({ "step_index": 9, "source": "SYSTEM", "type": "ERROR_MESSAGE", "status": "DONE",
            "error": "API error (attempt 1)" }),
    ]);
    let fourth = lines(&[
        json!({ "step_index": 10, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "content": "Reported." }),
    ]);
    let log = format!("{brain}/bb/.system_generated/logs/transcript_full.jsonl");
    let work = steps(json!([
        start("in_progress"),
        { "write": format!("{brain}/aa/.system_generated/subagents/bb.json"),
          "text": r#"{"conversationId":"bb","subagentDescriptor":{"role":"Reader"}}"# },
        { "write": log, "text": first, "wait": 1.2 },
        { "sessionUpdate": "tool_call", "toolCallId": "bb:call_9", "status": "in_progress",
          "kind": "execute", "title": "cat a", "rawInput": { "CommandLine": "cat a" } },
        start("completed"),
        { "write": log, "text": waits, "wait": 1.2 },
        { "write": log, "text": second, "wait": 0.7 },
        { "write": log, "text": third, "wait": 0.7 },
        { "write": log, "text": fourth, "wait": 0.7 },
        said("Done."),
    ]));
    let child = format!("subagent:{THREAD}:bb");
    let working = async {
        let runs = |f: &Fixture| f.state_of(&child) == "running/running";
        f.wait("the subagent to run", runs).await;
        // The protocol can only stop all of it, and Saint does not pretend otherwise.
        let stop = json!({ "type": "thread.turn.interrupt", "commandId": "stop-kid",
            "threadId": child, "createdAt": now_iso() });
        let refused = dispatch_command(f.state.clone(), stop).await.unwrap_err();
        assert!(refused.message.contains("cannot stop one subagent"));
        assert!(runs(&f));
    };
    let (turn, ()) = tokio::join!(run(&f, &work, json!({})), working);
    assert_eq!(turn["state"], "completed", "{turn}");
    assert_eq!(f.state_of(&child), "ready/completed");

    let db = f.state.db.as_ref().unwrap().lock().unwrap();
    let shell = db.get_thread_shell_json(&child).unwrap().unwrap();
    assert_eq!(shell["title"], "Reader");
    let messages = db.list_thread_messages_json(&child).unwrap();
    let texts: Vec<&str> = messages.iter().filter_map(|m| m["text"].as_str()).collect();
    assert_eq!(
        texts,
        [
            "Read it\nnow",
            "I will read it.",
            "Waiting for it.",
            "It is gone.",
            "Reported."
        ]
    );
    let shown = db.list_thread_activities_json(&child).unwrap();
    let has = |kind: &str, words: &str| {
        let mut rows = shown.iter();
        rows.any(|row| row["kind"] == kind && row.to_string().contains(words))
    };
    assert!(shown
        .iter()
        .any(|row| row.to_string().contains("Which file?")));
    assert!(has("tool.updated", "cat a") && has("tool.completed", "no such file"));

    // The turn's own thread has one row for it, which stays open as long as it works.
    let rows = db.list_thread_activities_json(THREAD).unwrap();
    assert!(rows.iter().all(|row| !row.to_string().contains("cat a")));
    let states: Vec<&Value> = rows
        .iter()
        .filter(|row| row["payload"]["data"]["receiverThreadId"] == "bb")
        .map(|row| &row["payload"]["data"]["agentStates"]["bb"]["status"])
        .collect();
    assert_eq!(states, ["running", "completed"]);
    let done = |row: &&Value| row["kind"] == "tool.completed";
    assert_eq!(rows.iter().filter(done).count(), 1);
}
