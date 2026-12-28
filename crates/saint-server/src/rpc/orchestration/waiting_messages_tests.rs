//! Messages sent while the agent works: they wait in the chat until it reads them, get a turn of
//! their own if it does not, and never run twice.

use super::claude_live::tests::{fixture, provider_fixture, Fixture, THREAD};
use super::*;
use crate::provider_runtime::LiveMessage;

/// Sends `text` into the running turn and returns its message.
async fn send_into(f: &Fixture, text: &str, extra: Value) -> String {
    let mut fields = json!({ "intoLiveTurn": true });
    fields
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    f.send(text, fields).await;
    let sent = messages(f).into_iter().rfind(|m| m["text"] == text).unwrap();
    sent["id"].as_str().unwrap().to_string()
}

fn messages(f: &Fixture) -> Vec<Value> {
    let db = f.state.db.as_ref().unwrap().lock().unwrap();
    db.list_thread_messages_json(THREAD).unwrap()
}

fn message(f: &Fixture, id: &str) -> Value {
    messages(f).into_iter().find(|m| m["id"] == id).unwrap()
}

/// What the clients were last told about a message.
fn told(f: &Fixture, id: &str) -> Value {
    let events = f.events().into_iter().rev();
    let mut sent = events.filter(|event| event["type"] == "thread.message-sent");
    let last = sent.find(|event| event["payload"]["messageId"] == id);
    last.unwrap()["payload"].clone()
}

async fn command(f: &Fixture, fields: Value) -> Result<Value, RpcError> {
    let mut command = json!({
        "commandId": Uuid::new_v4().to_string(), "threadId": THREAD, "createdAt": now_iso(),
    });
    command
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    dispatch_command(f.state.clone(), command).await
}

fn allow(f: &Fixture, what: &str) {
    std::fs::write(format!("{}.{what}", f.cli.display()), "").unwrap();
}

async fn prompts(f: &Fixture, count: usize) {
    f.wait("the prompts", |f| f.log("prompt").len() == count).await;
}

#[tokio::test]
async fn claude_reads_a_message_in_the_middle_of_its_turn() {
    let f = fixture();
    f.send("slow", json!({})).await;
    prompts(&f, 1).await;
    let id = send_into(&f, "read midway", json!({})).await;
    prompts(&f, 2).await;
    for seen in [message(&f, &id), told(&f, &id)] {
        assert_eq!(seen["waiting"], true);
        assert!(seen["readAt"].is_null());
    }

    allow(&f, "go");
    f.wait("the read", |f| !told(f, &id)["readAt"].is_null()).await;
    assert_eq!(f.turns_completed(), 0);
    for seen in [message(&f, &id), told(&f, &id)] {
        assert!(seen["waiting"].is_null(), "{seen}");
        assert!(seen["readAt"].as_str() >= seen["createdAt"].as_str());
        assert_eq!(seen["startsNewTurn"], false);
        assert_ne!(seen["dispatchMode"], "steer");
    }
    allow(&f, "end");
    f.wait("the end", |f| f.turns_completed() == 1).await;
    assert_eq!(f.payloads("turn.completed")[0]["state"], "completed");

    // It does not run again, and the turn after it does not hand it over.
    f.run("after", json!({})).await;
    let said: Vec<_> = f.log("prompt").into_iter().map(|(_, text)| text).collect();
    assert_eq!(said.len(), 3, "{said:?}");
    assert!(!said[2].as_str().unwrap().contains("read midway"));
    assert_eq!(f.turns_completed(), 2);
}

#[tokio::test]
async fn send_now_interrupts_and_the_message_runs_once() {
    let f = fixture();
    f.send("slow", json!({})).await;
    prompts(&f, 1).await;
    let id = send_into(&f, "second time", json!({})).await;
    prompts(&f, 2).await;
    let now = json!({ "type": "thread.message.send-now", "messageId": id });
    command(&f, now.clone()).await.unwrap();
    f.wait("both turns", |f| f.turns_completed() == 2).await;

    let states = f.payloads("turn.completed");
    assert_eq!(states[0]["state"], "interrupted");
    assert_eq!(states[1]["state"], "completed");
    // Given to the first turn, which never read it, and then to its own.
    assert_eq!(f.log("prompt").len(), 3);
    let seen = message(&f, &id);
    assert!(seen["waiting"].is_null() && seen["readAt"].is_null());
    assert!(seen["turnId"].is_string());
    assert_eq!(told(&f, &id)["startsNewTurn"], true);

    // A click that comes too late changes nothing; an unknown message is an error.
    command(&f, now).await.unwrap();
    assert_eq!(f.turns_completed(), 2);
    let unknown = json!({ "type": "thread.message.send-now", "messageId": "nope" });
    assert!(command(&f, unknown).await.is_err());
}

#[tokio::test]
async fn a_message_nobody_read_starts_its_own_turn() {
    let f = fixture();
    f.send("slow", json!({})).await;
    prompts(&f, 1).await;
    // A command is no part of a conversation, and what follows it does not overtake it.
    let first = send_into(&f, "/own turn", json!({})).await;
    let second = send_into(&f, "one result", json!({})).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(f.log("prompt").len(), 1);
    assert_eq!(told(&f, &first)["waiting"], true);
    assert_eq!(told(&f, &second)["waiting"], true);
    f.send("two results", json!({ "dispatchMode": "steer" })).await;
    f.wait("all turns", |f| f.turns_completed() >= 2).await;
    assert_eq!(message(&f, &first)["startsNewTurn"], Value::Null);
    assert!(message(&f, &first)["turnId"].is_string());
}

#[tokio::test]
async fn stop_ends_the_wait_and_the_next_message_brings_it_along() {
    let f = fixture();
    f.send("slow", json!({})).await;
    prompts(&f, 1).await;
    let id = send_into(&f, "second time", json!({})).await;
    prompts(&f, 2).await;
    command(&f, json!({ "type": "thread.turn.interrupt" })).await.unwrap();
    f.wait("the stop", |f| f.turns_completed() == 1).await;
    assert!(told(&f, &id)["waiting"].is_null());
    assert!(message(&f, &id)["waiting"].is_null());
    assert_eq!(f.log("prompt").len(), 2);

    let said = |f: &Fixture| f.log("prompt").pop().unwrap().1.as_str().unwrap().to_string();
    f.run("after", json!({})).await;
    let next = said(&f);
    assert!(next.contains("<unanswered_messages>") && next.contains("second time"), "{next}");
    f.run("again", json!({})).await;
    assert!(!said(&f).contains("second time"));
}

#[tokio::test]
async fn only_messages_with_the_settings_of_the_turn_join_it() {
    let f = fixture();
    let rt = &f.state.turn_runtime;
    let (steer, mut given) = mpsc::unbounded_channel::<LiveMessage>();
    assert!(rt.occupy(THREAD, "turn-1"));
    rt.register_active_turn(&f.state, THREAD, "turn-1", oneshot::channel().0, None).await;
    let first = send_into(&f, "one", json!({})).await;
    // A provider that learns late that it can take messages gets the ones that wait.
    let (_, runtime, interaction, _) = resolve_thread_execution_context(&f.state, THREAD, &json!({}));
    let (model, ..) = resolve_thread_execution_context(&f.state, THREAD, &json!({}));
    rt.let_waiting_join(&f.state, THREAD, "turn-1", (model, runtime, interaction)).await;
    rt.set_steer_sender(&f.state, THREAD, "turn-1", steer).await;
    let got = given.try_recv().unwrap();
    assert_eq!(got.waiting_id.as_deref(), Some(first.as_str()));
    assert_eq!(got.text, "one");

    send_into(&f, "two", json!({})).await;
    assert_eq!(given.try_recv().unwrap().text, "two");
    send_into(&f, "asks first", json!({ "runtimeMode": "approval-required" })).await;
    send_into(&f, "behind it", json!({})).await;
    assert!(given.try_recv().is_err());
    // Another device or an automation that queues does not join either.
    assert_eq!(rt.queued_turn_count(THREAD).await, 4);
}

const FAKE_CODEX: &str = r#"#!/usr/bin/env python3
import json, os, sys
log = open(__file__ + ".log", "a")
def note(kind, value):
    log.write(json.dumps([kind, os.getpid(), value]) + "\n"); log.flush()
def out(value):
    print(json.dumps({"jsonrpc": "2.0", **value}), flush=True)
def tell(method, params):
    out({"method": method, "params": {"threadId": "codex-thread", "turnId": "codex-turn", **params}})
def end(said):
    tell("item/agentMessage/delta", {"itemId": "m1", "delta": said})
    tell("turn/completed", {"turn": {"id": "codex-turn", "status": "completed"}})
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method in ("thread/start", "thread/resume"):
        out({"id": msg["id"], "result": {"thread": {"id": "codex-thread"}}})
    elif method == "turn/start":
        note("prompt", msg["params"]["input"])
        out({"id": msg["id"], "result": {"turn": {"id": "codex-turn"}}})
        if "slow" not in json.dumps(msg["params"]["input"]): end("own turn")
    elif method == "turn/steer":
        note("steer", msg["params"])
        if "refuse" in json.dumps(msg["params"]["input"]):
            out({"id": msg["id"], "error": {"code": -32600, "message": "cannot steer a review turn"}})
            end("alone")
            continue
        out({"id": msg["id"], "result": {"turnId": "codex-turn"}})
        tell("item/started", {"item": {"type": "userMessage", "id": "u2", "clientId": msg["params"].get("clientUserMessageId"), "content": msg["params"]["input"]}})
        end("both")
    elif "id" in msg and method:
        out({"id": msg["id"], "result": {}})
"#;

#[tokio::test]
async fn codex_reads_a_message_with_an_image_or_it_runs_afterwards() {
    let f = provider_fixture("codex", "gpt-5.4", FAKE_CODEX, "full-access");
    let picture = f.root.join("a.png");
    std::fs::write(&picture, "x").unwrap();
    f.send("slow", json!({})).await;
    f.wait("the prompt", |f| f.log("prompt").len() == 1).await;
    // A steer takes images too, and does not stop the turn for them.
    let rt = &f.state.turn_runtime;
    let steer = LiveMessage {
        waiting_id: None,
        text: "look".into(),
        images: vec![(picture.clone(), "image/png".into())],
    };
    rt.try_steer_active_turn(THREAD, steer).await;
    f.wait("the end", |f| f.turns_completed() == 1).await;
    let input = f.log("steer")[0].1["input"].clone();
    assert_eq!(input[1], json!({ "type": "localImage", "path": picture }));

    f.send("slow", json!({})).await;
    f.wait("the prompt", |f| f.log("prompt").len() == 2).await;
    let id = send_into(&f, "midway", json!({})).await;
    f.wait("the end", |f| f.turns_completed() == 2).await;
    assert_eq!(f.log("steer")[1].1["clientUserMessageId"], json!(id));
    assert!(message(&f, &id)["readAt"].is_string());
    assert_eq!(f.log("prompt").len(), 2);

    f.send("slow", json!({})).await;
    f.wait("the prompt", |f| f.log("prompt").len() == 3).await;
    let id = send_into(&f, "refuse", json!({})).await;
    f.wait("its own turn", |f| f.turns_completed() == 4).await;
    assert_eq!(f.log("prompt").len(), 4);
    let seen = message(&f, &id);
    assert!(seen["readAt"].is_null() && seen["waiting"].is_null() && seen["turnId"].is_string());
    assert!(f.payloads("runtime.warning").is_empty());
}
