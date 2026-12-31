//! Permission requests, questions and plans of a Claude turn, against a fake CLI that asks for
//! what its prompt lists.

use super::super::{
    claude_live::tests::{provider_fixture, Fixture, THREAD},
    dispatch_command, now_iso,
};
use super::*;

const FAKE: &str = r#"#!/usr/bin/env python3
import json, os, sys
log = open(__file__ + ".log", "a")
def note(kind, value):
    log.write(json.dumps([kind, os.getpid(), value]) + "\n"); log.flush()
def out(value):
    print(json.dumps({"session_id": "s-1", **value}), flush=True)
note("args", sys.argv[1:])
def finish():
    out({"type": "assistant", "message": {"id": "m", "content": [{"type": "text", "text": "done"}]}})
    out({"type": "result", "subtype": "success", "result": "done"})
waiting = set()
for line in sys.stdin:
    msg = json.loads(line)
    if msg["type"] == "control_response":
        response = msg["response"]
        waiting.discard(response["request_id"])
        note(response["request_id"], response.get("response", response.get("error")))
        if (response.get("response") or {}).get("continue") is False:
            out({"type": "result", "subtype": "success", "result": "", "terminal_reason": "hook_stopped"})
        elif not waiting: finish()
    elif msg["type"] == "control_request":
        kind = msg["request"]["subtype"]
        response = {"still_queued": []} if kind == "interrupt" else {}
        out({"type": "control_response", "response": {"subtype": "success", "request_id": msg["request_id"], "response": response}})
        if kind == "interrupt":
            out({"type": "result", "subtype": "error_during_execution", "is_error": True})
    else:
        text = msg["message"]["content"][-1]["text"]
        plan = json.loads(text[text.index("["):])
        waiting = {ask["id"] for ask in plan if "tool" in ask or "subtype" in ask}
        for ask in plan:
            if "cancel" in ask:
                waiting.discard(ask["cancel"])
                out({"type": "control_cancel_request", "request_id": ask["cancel"]})
            elif "line" in ask:
                out(ask["line"])
            elif "subtype" in ask:
                out({"type": "control_request", "request_id": ask["id"], "request": {key: ask[key] for key in ask if key != "id"}})
            else:
                out({"type": "assistant", "message": {"id": "m", "content": [{"type": "tool_use", "id": "tu-" + ask["id"], "name": ask["tool"], "input": ask["input"]}]}})
                out({"type": "control_request", "request_id": ask["id"], "request": {"subtype": "can_use_tool", "tool_name": ask["tool"], "input": ask["input"], "tool_use_id": "tu-" + ask["id"], "permission_suggestions": ask.get("suggestions", [])}})
        if not waiting: finish()
"#;

fn supervised() -> Fixture {
    provider_fixture(
        "claudeAgent",
        "claude-sonnet-5-5",
        FAKE,
        "approval-required",
    )
}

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

async fn decide(f: &Fixture, request: &Value, decision: &str) {
    respond(
        f,
        json!({ "type": "thread.approval.respond", "requestId": request["requestId"],
            "decision": decision }),
    )
    .await;
}

/// What the CLI was told about request `id`.
fn told(f: &Fixture, id: &str) -> Value {
    f.log(id).remove(0).1
}

#[tokio::test]
async fn open_approvals_are_answered_in_any_order() {
    let f = supervised();
    let asks = json!([
        { "id": "a", "tool": "Bash", "input": { "command": "rm x", "apiKey": "k" } },
        { "id": "b", "tool": "mcp__x__search", "input": { "token": "secret-value", "q": "hi" },
          "suggestions": [{ "type": "addRules" }] },
        { "id": "c", "subtype": "hook_callback" },
    ]);
    f.send(&asks.to_string(), json!({})).await;
    f.wait("cards", |f| f.payloads("approval.requested").len() == 2)
        .await;
    let cards = f.payloads("approval.requested");
    assert_eq!(cards[0]["requestKind"], "command");
    assert_eq!(cards[0]["detail"], "Bash: rm x");
    assert_eq!(cards[0]["sessionApprovalAvailable"], false);
    assert_eq!(cards[1]["requestKind"], "tool");
    assert_eq!(cards[1]["sessionApprovalAvailable"], true);
    assert!(!cards[1].to_string().contains("secret-value"));

    decide(&f, &cards[1], "acceptForSession").await;
    f.wait("second", |f| f.payloads("approval.resolved").len() == 1)
        .await;
    decide(&f, &cards[0], "decline").await;
    f.wait("end", |f| f.turns_completed() == 1).await;

    assert_eq!(
        told(&f, "a"),
        json!({ "behavior": "deny", "message": "User declined tool execution.", "toolUseID": "tu-a" })
    );
    assert_eq!(
        told(&f, "b"),
        json!({ "behavior": "allow", "updatedInput": { "token": "secret-value", "q": "hi" },
            "updatedPermissions": [{ "type": "addRules" }], "toolUseID": "tu-b" })
    );
    assert_eq!(told(&f, "c"), "Unsupported control request: hook_callback");
    let resolved = f.payloads("approval.resolved");
    assert_eq!(resolved[0]["requestId"], cards[1]["requestId"]);
    assert_eq!(resolved[1]["decision"], "decline");
    let args = f.log("args").remove(0).1;
    let args = args.as_array().unwrap();
    let flag = args
        .iter()
        .position(|arg| arg == "--permission-prompt-tool");
    assert_eq!(args[flag.unwrap() + 1], "stdio");
}

#[tokio::test]
async fn allowing_commands_for_the_session_lasts_as_long_as_the_process() {
    let f = supervised();
    let bash = |id: &str| json!([{ "id": id, "tool": "Bash", "input": { "command": "ls" } }]);
    f.send(&bash("a").to_string(), json!({})).await;
    f.wait("card", |f| f.payloads("approval.requested").len() == 1)
        .await;
    decide(&f, &f.payloads("approval.requested")[0], "acceptForSession").await;
    f.wait("first", |f| f.turns_completed() == 1).await;
    f.send(&bash("b").to_string(), json!({})).await;
    f.wait("second", |f| f.turns_completed() == 2).await;
    assert_eq!(told(&f, "b")["behavior"], "allow");
    assert_eq!(f.payloads("approval.requested").len(), 1);
}

#[tokio::test]
async fn questions_go_to_the_user_and_answers_back_by_question_text() {
    let f = supervised();
    let question = |header: &str, text: &str| {
        json!({ "header": header, "question": text, "multiSelect": true,
            "options": [{ "label": "A", "description": "" }, { "label": "B", "description": "b" }] })
    };
    let input = json!({ "questions": [question("Pick", "Which? "), question("Pick", "Again?")] });
    let asks = json!([{ "id": "q", "tool": "AskUserQuestion", "input": input }]);
    f.send(&asks.to_string(), json!({})).await;
    f.wait("question", |f| {
        f.payloads("user-input.requested").len() == 1
    })
    .await;
    let asked = f.payloads("user-input.requested").remove(0);
    assert_eq!(asked["questions"][0]["id"], "Pick");
    assert_eq!(asked["questions"][0]["options"][0]["description"], "A");
    assert_eq!(asked["questions"][1]["id"], "q-1");
    respond(
        &f,
        json!({ "type": "thread.user-input.respond", "requestId": asked["requestId"],
            "answers": { "Pick": ["A", "B"], "q-1": "B" } }),
    )
    .await;
    f.wait("end", |f| f.turns_completed() == 1).await;
    let answers = json!({ "Which? ": "A, B", "Again?": "B" });
    let told = told(&f, "q");
    assert_eq!(told["updatedInput"]["answers"], answers);
    assert_eq!(told["updatedInput"]["questions"], input["questions"]);
    assert_eq!(f.payloads("user-input.resolved")[0]["answers"], answers);
    // The question is its own row in the transcript.
    assert!(f.payloads("tool.started").is_empty());
}

#[tokio::test]
async fn a_plan_is_kept_until_a_turn_implements_it() {
    let f = supervised();
    let asks =
        json!([{ "id": "p", "tool": "ExitPlanMode", "input": { "plan": " # Plan\n1. do " } }]);
    f.send(&asks.to_string(), json!({ "interactionMode": "plan" }))
        .await;
    f.wait("plan", |f| f.turns_completed() == 1).await;
    assert_eq!(told(&f, "p")["behavior"], "deny");
    let thread = || {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.get_thread_json(THREAD).unwrap().unwrap()
    };
    let shell = || {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.get_thread_shell_json(THREAD).unwrap().unwrap()
    };
    let plan = thread()["proposedPlans"][0].clone();
    assert_eq!(plan["planMarkdown"], "# Plan\n1. do");
    assert_eq!(plan["implementedAt"], Value::Null);
    assert_eq!(shell()["hasActionableProposedPlan"], true);
    assert!(f
        .journal_types()
        .contains(&"turn.proposed.completed".to_string()));

    let source = json!({ "threadId": THREAD, "planId": plan["id"] });
    f.send("[]", json!({ "sourceProposedPlan": source })).await;
    f.wait("implementation", |f| f.turns_completed() == 2).await;
    let plan = thread()["proposedPlans"][0].clone();
    assert_eq!(plan["implementationThreadId"], THREAD);
    assert!(plan["implementedAt"].is_string());
    assert_eq!(shell()["hasActionableProposedPlan"], false);
    assert_eq!(thread()["latestTurn"]["sourceProposedPlan"], source);

    let missing = json!({ "type": "thread.turn.start", "commandId": "x", "threadId": THREAD,
        "message": { "messageId": "m", "role": "user", "text": "go", "attachments": [] },
        "sourceProposedPlan": { "threadId": THREAD, "planId": "none" }, "createdAt": now_iso() });
    let refused = dispatch_command(f.state.clone(), missing).await;
    assert!(refused.unwrap_err().message.contains("does not exist"));
}

#[tokio::test]
async fn withdrawn_and_interrupted_requests_close_their_cards() {
    let f = supervised();
    let asks = json!([
        { "id": "a", "tool": "Write", "input": { "file_path": "x" } },
        { "cancel": "a" },
        { "id": "b", "tool": "Bash", "input": { "command": "sleep" } },
    ]);
    f.send(&asks.to_string(), json!({})).await;
    f.wait("cards", |f| f.payloads("approval.requested").len() == 2)
        .await;
    f.wait("withdrawal", |f| f.payloads("approval.resolved").len() == 1)
        .await;
    let cards = f.payloads("approval.requested");
    assert_eq!(cards[0]["requestKind"], "file-change");
    let late = json!({ "type": "thread.approval.respond", "commandId": "late", "threadId": THREAD,
        "requestId": cards[0]["requestId"], "decision": "accept", "createdAt": now_iso() });
    assert!(dispatch_command(f.state.clone(), late).await.is_err());

    respond(&f, json!({ "type": "thread.turn.interrupt" })).await;
    f.wait("interrupt", |f| f.turns_completed() == 1).await;
    let resolved = f.payloads("approval.resolved");
    assert_eq!(resolved.len(), 2);
    for (card, resolved) in cards.iter().zip(&resolved) {
        assert_eq!(resolved["requestId"], card["requestId"]);
        assert_eq!(resolved["decision"], "cancel");
    }
    assert!(f.log("a").is_empty() && f.log("b").is_empty());
}

#[tokio::test]
async fn a_long_shell_output_is_short_for_the_model_and_whole_in_the_transcript() {
    let f = provider_fixture("claudeAgent", "claude-sonnet-5-5", FAKE, "full-access");
    let full: String = (0..400).map(|n| format!("   Compiling crate number {n}\n")).collect();
    let hook = |id: &str, call: &str, command: &str, stdout: &str| {
        json!({
            "id": id, "subtype": "hook_callback", "callback_id": "saint-shell-output",
            "tool_use_id": call,
            "input": {
                "tool_name": "Bash", "tool_input": { "command": command },
                "tool_response": { "stdout": stdout, "stderr": "", "interrupted": false },
            },
        })
    };
    let used = json!({ "type": "tool_use", "id": "tu-1", "name": "Bash", "input": { "command": "cargo build" } });
    let result = json!({ "type": "tool_result", "tool_use_id": "tu-1", "content": "short" });
    let asks = json!([
        { "line": { "type": "assistant", "message": { "id": "m", "content": [used] } } },
        hook("build", "tu-1", "cargo build", &full),
        { "line": { "type": "user", "message": { "content": [result] }, "tool_use_result": { "stdout": "short" } } },
        hook("read", "tu-2", "cat Cargo.toml", &full),
        hook("small", "tu-3", "cargo build", "ok"),
        hook("huge", "tu-4", "cargo build", &full.repeat(3)),
    ]);
    f.send(&asks.to_string(), json!({})).await;
    f.wait("end", |f| f.turns_completed() == 1).await;

    let build = told(&f, "build");
    let output = &build["hookSpecificOutput"]["updatedToolOutput"];
    let shown = output["stdout"].as_str().unwrap();
    assert_eq!(output["interrupted"], false);
    assert!(shown.len() < full.len() / 2 && shown.contains("saint_get"));
    let read = told(&f, "read");
    assert!(read["hookSpecificOutput"]["updatedToolOutput"].is_null());
    let reminder = read["hookSpecificOutput"]["additionalContext"].as_str();
    assert!(reminder.unwrap().contains("saint_code_read"));
    assert_eq!(told(&f, "small"), json!({}));
    assert_eq!(told(&f, "huge"), json!({}), "Claude keeps this one in a file");
    let rows = f.payloads("tool.completed");
    assert!(rows.iter().any(|row| row.to_string().contains("Compiling crate number 200")));
}

#[tokio::test]
async fn a_command_claude_waits_for_goes_to_saints_shell() {
    let f = provider_fixture("claudeAgent", "claude-sonnet-5-5", FAKE, "full-access");
    let hook = |id: &str, input: Value, agent: Value| {
        let mut hook = json!({ "tool_name": "Bash", "tool_input": input });
        if !agent.is_null() {
            hook["agent_id"] = json!("a");
            hook["agent_type"] = agent;
        }
        json!({
            "id": id, "subtype": "hook_callback", "callback_id": "saint-own-shell",
            "tool_use_id": id, "input": hook,
        })
    };
    let used = json!({ "type": "tool_use", "id": "tu-s", "name": "mcp__saint__saint_shell", "input": { "command": "git status" } });
    let result = json!({ "type": "tool_result", "tool_use_id": "tu-s", "content": [{ "type": "text", "text": "clean" }] });
    let asks = json!([
        hook("wait", json!({ "command": "git status" }), json!(null)),
        hook("build", json!({ "command": "git status" }), json!("build")),
        hook("own-agent", json!({ "command": "git status" }), json!("mine")),
        hook("background", json!({ "command": "npm run dev", "run_in_background": true }), json!(null)),
        { "line": { "type": "assistant", "message": { "id": "m", "content": [used] } } },
        { "line": { "type": "user", "message": { "content": [result] } } },
    ]);
    f.send(&asks.to_string(), json!({})).await;
    f.wait("end", |f| f.turns_completed() == 1).await;
    for (id, denied) in [("wait", true), ("build", true), ("own-agent", false), ("background", false)] {
        let decision = &told(&f, id)["hookSpecificOutput"]["permissionDecision"];
        assert_eq!(*decision == "deny", denied, "{id}");
    }
    // Its row is the one Claude's shell would have.
    let row = &f.payloads("tool.completed")[0];
    assert_eq!((&row["detail"], &row["itemType"]), (&json!("Bash: git status"), &json!("command_execution")));
    assert_eq!((&row["data"]["toolName"], &row["data"]["result"]["content"]), (&json!("Bash"), &json!("clean")));
}

#[tokio::test]
async fn a_batch_that_finishes_the_work_ends_the_turn_with_its_reply() {
    let input = json!({ "calls": [{ "tool": "saint_run_check" }], "reply": "Fixed, and the tests pass." });
    let batch = |ok: bool| {
        let check = json!({ "tool": "saint_run_check", "ok": ok, "result": { "ok": ok } });
        let body = json!({ "ok": ok, "results": [check] }).to_string();
        let name = "mcp__saint__saint_batch";
        let used = json!({ "type": "tool_use", "id": "tu-b", "name": name, "input": input });
        json!([
            { "line": { "type": "assistant", "message": { "id": "b", "content": [used] } } },
            {
                "id": "batch", "subtype": "hook_callback", "callback_id": "saint-batch-reply",
                "tool_use_id": "tu-b",
                "input": {
                    "tool_name": name, "tool_input": input,
                    "tool_response": [{ "type": "text", "text": body }],
                },
            },
        ])
        .to_string()
    };
    for (ok, answer) in [(true, "Fixed, and the tests pass."), (false, "done")] {
        let f = provider_fixture("claudeAgent", "claude-sonnet-5-5", FAKE, "full-access");
        f.send(&batch(ok), json!({})).await;
        f.wait("end", |f| f.turns_completed() == 1).await;
        assert_eq!(told(&f, "batch")["continue"].is_null(), !ok);
        let events = f.events();
        let said = events.iter().map(|event| &event["payload"]);
        let said = said.filter(|message| message["role"] == "assistant" && message["streaming"] == false);
        assert_eq!(said.map(|message| &message["text"]).fold(&Value::Null, |_, text| text), answer);
        assert_eq!(f.payloads("turn.completed")[0]["state"], "completed");
    }
}

#[tokio::test]
async fn a_launched_subagent_gets_the_effort_of_its_task() {
    let f = provider_fixture("claudeAgent", "claude-sonnet-5-5", FAKE, "full-access");
    let launch = json!({ "description": "Typo", "prompt": "Fix the typo in README.md" });
    let hook = |id: &str, input: Value| {
        json!({
            "id": id, "subtype": "hook_callback", "callback_id": "saint-subagent-effort",
            "tool_use_id": "tu-a",
            "input": { "tool_name": "Agent", "tool_input": input, "model": "claude-sonnet-5-5" },
        })
    };
    let asks = json!([
        { "id": "a", "tool": "Agent", "input": launch },
        hook("auto", launch.clone()),
        hook("named", json!({ "prompt": "Fix the typo", "effort": "high" })),
    ]);
    f.send(&asks.to_string(), json!({})).await;
    f.wait("end", |f| f.turns_completed() == 1).await;

    let mut chosen = launch.clone();
    chosen["effort"] = json!("low");
    assert_eq!(
        told(&f, "auto"),
        json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "updatedInput": chosen } })
    );
    assert_eq!(told(&f, "named"), json!({}));
    let shown = f.payloads("tool.updated");
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0]["data"]["effort"], "low");
}
