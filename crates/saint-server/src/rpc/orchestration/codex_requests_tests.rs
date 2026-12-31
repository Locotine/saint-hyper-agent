//! Requests a Codex turn puts to the user, against a fake `codex app-server`.

use super::claude_live::tests::{provider_fixture, Fixture, THREAD};
use super::*;

const FAKE_CODEX: &str = r#"#!/usr/bin/env python3
import json, os, sys
log = open(__file__ + ".log", "a")
def out(value):
    print(json.dumps({"jsonrpc": "2.0", **value}), flush=True)
def ask(id, method, params):
    out({"id": id, "method": method, "params": params})
    while True:
        msg = json.loads(sys.stdin.readline())
        if msg.get("id") == id and "method" not in msg:
            log.write(json.dumps([method, os.getpid(), msg.get("result", msg.get("error"))]) + "\n"); log.flush()
            return
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method == "thread/start":
        log.write(json.dumps(["config", os.getpid(), msg["params"].get("config")]) + "\n"); log.flush()
        out({"id": msg["id"], "result": {"thread": {"id": "codex-thread"}}})
    elif method == "turn/start":
        out({"id": msg["id"], "result": {"turn": {"id": "codex-turn"}}})
        ask("a1", "item/commandExecution/requestApproval", {"command": "rm -r build", "itemId": "i1"})
        ask("a2", "item/tool/requestUserInput", {"questions": [{"id": "q", "header": "Name", "question": "Which name?", "options": None}]})
        ask("a3", "item/tool/requestUserInput", {"questions": []})
        ask("a4", "mcpServer/elicitation/request", {"message": "Open this page", "url": "https://example.com"})
        ask("a5", "item/unknown/request", {})
        out({"method": "item/agentMessage/delta", "params": {"threadId": "codex-thread", "turnId": "codex-turn", "itemId": "m1", "delta": "finished"}})
        out({"method": "turn/completed", "params": {"threadId": "codex-thread", "turn": {"id": "codex-turn", "status": "completed"}}})
    elif "id" in msg and method:
        out({"id": msg["id"], "result": {}})
"#;

async fn respond(f: &Fixture, fields: Value) {
    let mut command = json!({
        "commandId": Uuid::new_v4().to_string(), "threadId": THREAD, "createdAt": now_iso(),
    });
    command
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    dispatch_command(f.state.clone(), command).await.unwrap();
}

#[tokio::test]
async fn codex_requests_reach_the_user_and_unrenderable_ones_are_answered() {
    let f = provider_fixture("codex", "gpt-5.4", FAKE_CODEX, "approval-required");
    let options = json!({ "contextWindow": "872k" });
    let selection = json!({ "provider": "codex", "model": "gpt-5.4", "options": options });
    f.send("go", json!({ "modelSelection": selection })).await;
    f.wait("approval", |f| f.payloads("approval.requested").len() == 1)
        .await;
    let approval = f.payloads("approval.requested").remove(0);
    assert_eq!(f.log("config")[0].1, json!({ "model_context_window": 872_000 }));
    assert_eq!(approval["requestKind"], "command");
    assert_eq!(approval["detail"], "rm -r build");
    let request = approval["requestId"].clone();
    respond(
        &f,
        json!({ "type": "thread.approval.respond", "requestId": request, "decision": "decline" }),
    )
    .await;

    f.wait("question", |f| {
        f.payloads("user-input.requested").len() == 1
    })
    .await;
    assert_eq!(
        f.payloads("approval.resolved"),
        [json!({ "requestId": request, "requestKind": "command",
            "requestType": "command_execution_approval", "decision": "decline" })]
    );
    let question = f.payloads("user-input.requested").remove(0);
    assert_eq!(question["questions"][0]["options"], json!([]));
    respond(
        &f,
        json!({ "type": "thread.user-input.respond", "requestId": question["requestId"],
            "answers": { "q": "saint" } }),
    )
    .await;

    f.wait("end", |f| f.turns_completed() == 1).await;
    assert_eq!(
        f.payloads("user-input.resolved"),
        [json!({ "requestId": question["requestId"], "answers": { "q": "saint" } })]
    );
    let sent = |method: &str| -> Vec<Value> { f.log(method).into_iter().map(|e| e.1).collect() };
    assert_eq!(
        sent("item/commandExecution/requestApproval"),
        [json!({ "decision": "decline" })]
    );
    let answers = sent("item/tool/requestUserInput");
    assert_eq!(
        answers[0],
        json!({ "answers": { "q": { "answers": ["saint"] } } })
    );
    assert_eq!(answers[1]["code"], -32602);
    assert_eq!(sent("mcpServer/elicitation/request")[0]["action"], "cancel");
    assert_eq!(sent("item/unknown/request")[0]["code"], -32601);
    assert_eq!(f.payloads("runtime.error").len(), 2);
    assert_eq!(f.payloads("turn.completed")[0]["state"], "completed");
    assert_eq!(
        f.journal_types(),
        [
            "turn.started",
            "request.opened",
            "request.resolved",
            "user-input.requested",
            "user-input.resolved",
            "runtime.error",
            "runtime.error",
            "item.completed",
            "turn.completed",
        ]
    );
    let turn = f.journal()[0]["turnId"].clone();
    let db = f.state.db.as_ref().unwrap().lock().unwrap();
    assert!(db
        .gateway_child_completed_run(THREAD, turn.as_str().unwrap())
        .unwrap());
}

/// Answers a plan turn with a plan and any other turn with two commands that need approval.
const FAKE_PLANNER: &str = r##"#!/usr/bin/env python3
import json, os, sys
log = open(__file__ + ".log", "a")
def note(kind, value):
    log.write(json.dumps([kind, os.getpid(), value]) + "\n"); log.flush()
def out(value):
    print(json.dumps({"jsonrpc": "2.0", **value}), flush=True)
def tell(method, params):
    out({"method": method, "params": {"threadId": "codex-thread", "turnId": "codex-turn", **params}})
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method in ("thread/start", "thread/resume"):
        note(method, msg["params"])
        out({"id": msg["id"], "result": {"thread": {"id": "codex-thread"}, "model": "gpt-own", "reasoningEffort": "low"}})
    elif method == "turn/start":
        note(method, msg["params"])
        out({"id": msg["id"], "result": {"turn": {"id": "codex-turn"}}})
        if msg["params"]["collaborationMode"]["mode"] == "plan":
            tell("turn/plan/updated", {"plan": [{"step": "read", "status": "inProgress"}]})
            for used in (1, 1, 2):
                tell("account/rateLimits/updated", {"rateLimits": {"primary": {"usedPercent": used}}})
            tell("item/plan/delta", {"itemId": "p", "delta": "# Pl"})
            tell("item/completed", {"item": {"type": "plan", "id": "p", "text": "# Plan"}})
        else:
            for id in ("a1", "a2"):
                out({"id": id, "method": "item/commandExecution/requestApproval", "params": {"command": "ls", "itemId": id}})
                while True:
                    answer = json.loads(sys.stdin.readline())
                    if answer.get("id") == id: break
                note("answer", answer["result"]["decision"])
            tell("item/started", {"item": {"type": "commandExecution", "id": "c", "command": "ls"}})
            tell("item/completed", {"item": {"type": "commandExecution", "id": "c", "command": "ls", "aggregatedOutput": "a.rs"}})
            tell("item/completed", {"item": {"type": "imageGeneration", "id": "g", "result": "AAAA", "savedPath": "/h/g.png"}})
        tell("item/agentMessage/delta", {"itemId": "m1", "delta": "finished"})
        tell("turn/completed", {"turn": {"id": "codex-turn", "status": "completed"}})
    elif "id" in msg and method:
        out({"id": msg["id"], "result": {}})
"##;

#[tokio::test]
async fn codex_plans_first_and_remembers_a_session_wide_approval() {
    let f = provider_fixture("codex", "gpt-5.4", FAKE_PLANNER, "approval-required");
    f.send("plan it", json!({ "interactionMode": "plan" }))
        .await;
    f.wait("plan", |f| f.turns_completed() == 1).await;
    let plan = {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.list_thread_proposed_plans_json(THREAD).unwrap()
    };
    assert_eq!(plan[0]["planMarkdown"], "# Plan");
    assert_eq!(
        f.payloads("turn.tasks.updated"),
        [json!({ "tasks": [{ "task": "read", "status": "inProgress" }] })]
    );
    // An unchanged report is not stored again.
    assert_eq!(f.payloads("account.rate-limits.updated").len(), 2);

    f.send("do it", json!({ "interactionMode": "default" }))
        .await;
    f.wait("approval", |f| f.payloads("approval.requested").len() == 1)
        .await;
    let request = f.payloads("approval.requested")[0]["requestId"].clone();
    respond(
        &f,
        json!({ "type": "thread.approval.respond", "requestId": request,
            "decision": "acceptForSession" }),
    )
    .await;
    f.wait("work", |f| f.turns_completed() == 2).await;
    let done = f.payloads("tool.completed");
    assert_eq!(done[0]["itemType"], "command_execution");
    assert_eq!(done[0]["data"]["item"]["aggregatedOutput"], "a.rs");
    assert_eq!(done[1]["data"]["path"], "/h/g.png");
    let said = {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.list_thread_messages_json(THREAD).unwrap()
    };
    let said = said.last().unwrap()["text"].as_str().unwrap().to_string();
    assert_eq!(said, "finished\n\n![Generated image](/h/g.png)");
    // The next turn is a new process, and still does not ask.
    f.send("again", json!({ "interactionMode": "default" }))
        .await;
    f.wait("more work", |f| f.turns_completed() == 3).await;
    assert_eq!(f.payloads("approval.requested").len(), 1);
    let answers: Vec<Value> = f.log("answer").into_iter().map(|e| e.1).collect();
    assert_eq!(answers, ["acceptForSession", "accept", "accept", "accept"]);

    let turns: Vec<Value> = f.log("turn/start").into_iter().map(|e| e.1).collect();
    let modes: Vec<&Value> = turns
        .iter()
        .map(|t| &t["collaborationMode"]["mode"])
        .collect();
    assert_eq!(modes, ["plan", "default", "default"]);
    assert_eq!(
        turns[0]["collaborationMode"]["settings"]["model"],
        "gpt-5.4"
    );
}

/// Starts a command on "go" and says nothing more; answers anything else.
const FAKE_WORKER: &str = r#"#!/usr/bin/env python3
import json, os, sys
log = open(__file__ + ".log", "a")
def tell(method, params):
    print(json.dumps({"jsonrpc": "2.0", "method": method, "params": {"threadId": "codex-thread", "turnId": "codex-turn", **params}}), flush=True)
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if "id" not in msg or not method: continue
    result = {}
    if method in ("thread/start", "thread/resume"): result = {"thread": {"id": "codex-thread"}}
    if method == "turn/start": result = {"turn": {"id": "codex-turn"}}
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
    if method == "turn/start":
        text = msg["params"]["input"][0]["text"]
        log.write(json.dumps(["said", os.getpid(), text]) + "\n"); log.flush()
        if text.endswith("\n\ngo") or text == "go":
            tell("item/started", {"item": {"type": "commandExecution", "id": "c", "command": "deploy it"}})
        else:
            tell("item/agentMessage/delta", {"itemId": "m1", "delta": "finished"})
            tell("turn/completed", {"turn": {"id": "codex-turn", "status": "completed"}})
"#;

#[tokio::test]
async fn codex_hears_of_a_cut_off_command_with_a_command_or_a_message() {
    let f = provider_fixture("codex", "gpt-5.4", FAKE_WORKER, "full-access");
    f.send("go", json!({})).await;
    f.wait("the call", |f| f.payloads("tool.started").len() == 1)
        .await;
    respond(&f, json!({ "type": "thread.turn.interrupt" })).await;
    f.wait("the stop", |f| f.turns_completed() == 1).await;
    for text in ["/check it", "go on", "and on"] {
        f.run(text, json!({})).await;
    }
    let said: Vec<Value> = f.log("said").into_iter().map(|e| e.1).collect();
    let said: Vec<&str> = said.iter().map(|text| text.as_str().unwrap()).collect();
    let named = |text: &str| text.contains("<stopped_calls>") && text.contains(": deploy it\n");
    assert!(said[1].starts_with("/check it\n\n") && named(said[1]), "{}", said[1]);
    assert!(said[2].ends_with("\n\ngo on") && named(said[2]), "{}", said[2]);
    assert!(!said[3].contains("<stopped_calls>"), "{}", said[3]);
}

/// Asks a question in its answer and goes on.
const FAKE_ASKER: &str = r#"#!/usr/bin/env python3
import json, os, sys
log = open(__file__ + ".log", "a")
def out(value):
    print(json.dumps({"jsonrpc": "2.0", **value}), flush=True)
def tell(method, params):
    out({"method": method, "params": {"threadId": "codex-thread", "turnId": "codex-turn", **params}})
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method in ("thread/start", "thread/resume"):
        out({"id": msg["id"], "result": {"thread": {"id": "codex-thread"}}})
    elif method == "turn/start":
        log.write(json.dumps([method, os.getpid(), msg["params"]]) + "\n"); log.flush()
        out({"id": msg["id"], "result": {"turn": {"id": "codex-turn"}}})
        if "Which name?" not in json.dumps(msg["params"]["input"]):
            tell("item/agentMessage/delta", {"itemId": "m1", "delta": "Before."})
            tell("item/completed", {"item": {"type": "agentMessage", "id": "m1", "text": "Before."}})
            tell("item/completed", {"item": {"type": "agentMessage", "id": "m2", "text": "Two things.",
                "questions": [{"title": " Which name? ", "options": ["a", "b"]}, {"title": "Why?", "options": None}]}})
        tell("item/agentMessage/delta", {"itemId": "m3", "delta": "finished"})
        tell("turn/completed", {"turn": {"id": "codex-turn", "status": "completed"}})
    elif "id" in msg and method:
        out({"id": msg["id"], "result": {}})
"#;

#[tokio::test]
async fn a_question_that_does_not_wait_is_answered_once_by_a_message() {
    let f = provider_fixture("codex", "gpt-5.4", FAKE_ASKER, "full-access");
    let messages = || {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.list_thread_messages_json(THREAD).unwrap()
    };
    f.send("go", json!({})).await;
    f.wait("end", |f| f.turns_completed() == 1).await;
    let texts = |messages: &[Value]| -> Vec<String> {
        let text = |message: &Value| message["text"].as_str().unwrap().to_owned();
        messages.iter().map(text).collect()
    };
    let shown = messages();
    assert_eq!(texts(&shown), ["go", "Before.", "Two things.", "finished"]);
    assert_eq!(
        shown[2]["asyncUserInput"],
        json!({ "questions": [{ "title": "Which name?", "options": ["a", "b"] }, { "title": "Why?" }] })
    );

    let answer = |id: &str, answers: Value| {
        let command = json!({
            "type": "thread.turn.start", "commandId": Uuid::new_v4().to_string(),
            "threadId": THREAD, "createdAt": now_iso(),
            "message": { "messageId": id, "role": "user", "text": "ignored", "attachments": [] },
            "asyncUserInputResponse": { "messageId": shown[2]["id"], "answers": answers },
        });
        dispatch_command(f.state.clone(), command)
    };
    let refused = answer("r0", json!(["a"])).await.unwrap_err();
    assert!(refused.message.contains("one answer per question"));
    answer("r1", json!(["a", "short"])).await.unwrap();
    let refused = answer("r2", json!(["b", "long"])).await.unwrap_err();
    assert!(refused.message.contains("already been answered"));

    f.wait("answered", |f| f.turns_completed() == 2).await;
    let shown = messages();
    assert_eq!(shown[4]["text"], "Which name?\na\n\nWhy?\nshort");
    assert_eq!(shown[4]["source"], "async-user-input");
    let input = &shown[2]["asyncUserInput"];
    assert_eq!(
        input["response"],
        json!({ "messageId": "r1", "answers": ["a", "short"] })
    );
    assert!(input["responseSequence"].as_i64().unwrap() > 0);

    let db = f.state.db.as_ref().unwrap().lock().unwrap();
    db.delete_thread_messages_by_ids(THREAD, &["r1".to_string()])
        .unwrap();
    let shown = db.list_thread_messages_json(THREAD).unwrap();
    assert!(shown[2]["asyncUserInput"]["response"].is_null());
}

#[tokio::test]
async fn a_codex_that_dies_in_the_middle_of_its_answer_fails_the_turn() {
    let dies = FAKE_CODEX.replace(
        r#"        ask("a1","#,
        r#"        out({"method": "item/agentMessage/delta", "params": {"threadId": "codex-thread", "turnId": "codex-turn", "itemId": "m1", "delta": "half"}})
        sys.stderr.write("out of memory\n"); sys.stderr.flush()
        os._exit(137)
        ask("a1","#,
    );
    let f = provider_fixture("codex", "gpt-5.4", &dies, "approval-required");
    f.send("go", json!({})).await;
    let state = |f: &Fixture| {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.get_thread_shell_json(THREAD).unwrap().unwrap()["latestTurn"]["state"].clone()
    };
    f.wait("the end", |f| state(f) != "running").await;
    assert_eq!(state(&f), "error");
    let db = f.state.db.as_ref().unwrap().lock().unwrap();
    let said = db.list_thread_messages_json(THREAD).unwrap().pop().unwrap();
    assert_eq!(
        (&said["role"], &said["text"]),
        (&json!("assistant"), &json!("half"))
    );
}
