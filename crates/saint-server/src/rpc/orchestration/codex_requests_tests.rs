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
    f.send("go", json!({})).await;
    f.wait("approval", |f| f.payloads("approval.requested").len() == 1)
        .await;
    let approval = f.payloads("approval.requested").remove(0);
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
