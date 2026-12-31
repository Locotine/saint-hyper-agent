//! Turns against a fake `opencode serve`: the CLI is a script that names a server in this
//! process, and each test plays the events.

use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{Arc, Mutex},
};

use axum::{
    body::Bytes,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{
        sse::{Event, Sse},
        IntoResponse, Response,
    },
    Json, Router,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use super::super::{
    claude_live::tests::{provider_fixture, Fixture, THREAD},
    dispatch_command, now_iso,
};

struct Fake {
    base: String,
    log: Mutex<Vec<(String, Value)>>,
    answers: Mutex<HashMap<String, (u16, Value)>>,
    events: broadcast::Sender<Value>,
}

impl Fake {
    fn answer(&self, request: &str, status: u16, body: Value) {
        let mut answers = self.answers.lock().unwrap();
        answers.insert(request.to_string(), (status, body));
    }

    fn got(&self, request: &str) -> Vec<Value> {
        let log = self.log.lock().unwrap();
        let of = log.iter().filter(|(name, _)| name == request);
        of.map(|(_, body)| body.clone()).collect()
    }

    fn event(&self, kind: &str, properties: Value) {
        let event = json!({ "id": "evt", "type": kind, "properties": properties });
        self.events.send(event).unwrap();
    }

    fn part(&self, session: &str, part: Value) {
        let mut part = part;
        part["sessionID"] = json!(session);
        self.event(
            "message.part.updated",
            json!({ "sessionID": session, "part": part }),
        );
    }

    fn message(&self, info: Value) {
        let mut info = info;
        info["sessionID"] = json!("ses_1");
        info["providerID"] = json!("p");
        info["modelID"] = json!("m");
        self.event(
            "message.updated",
            json!({ "sessionID": "ses_1", "info": info }),
        );
    }

    fn status(&self, kind: &str) {
        self.event(
            "session.status",
            json!({ "sessionID": "ses_1", "status": { "type": kind } }),
        );
    }

    /// A whole answer.
    fn reply(&self, message: &str, said: &str) {
        self.status("busy");
        self.message(json!({ "id": message, "role": "assistant" }));
        let id = format!("prt_{message}");
        self.part(
            "ses_1",
            json!({ "id": id, "messageID": message, "type": "text", "text": said }),
        );
        self.message(json!({ "id": message, "role": "assistant", "finish": "stop" }));
        self.status("idle");
    }
}

async fn serve(
    fake: Arc<Fake>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !headers.contains_key("authorization") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let request = format!("{method} {}", uri.path());
    if matches!(request.as_str(), "GET /event" | "GET /api/event") {
        let hello = json!({ "type": "server.connected", "properties": {} });
        let events = futures_util::stream::unfold(fake.events.subscribe(), |mut events| async {
            events.recv().await.ok().map(|event| (event, events))
        });
        let events = futures_util::stream::iter([hello]).chain(events);
        let events =
            events.map(|event| Ok::<_, Infallible>(Event::default().data(event.to_string())));
        return Sse::new(events).into_response();
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    fake.log.lock().unwrap().push((request.clone(), body));
    let answer = fake.answers.lock().unwrap().get(&request).cloned();
    match answer {
        Some((status, body)) => (StatusCode::from_u16(status).unwrap(), Json(body)).into_response(),
        None => Json(Value::Null).into_response(),
    }
}

/// A thread whose OpenCode is the fake.
async fn opencode(runtime_mode: &str) -> (Fixture, Arc<Fake>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let fake = Arc::new(Fake {
        base: base.clone(),
        log: Mutex::default(),
        answers: Mutex::default(),
        events: broadcast::channel(256).0,
    });
    fake.answer("GET /api/info", 404, Value::Null);
    fake.answer("POST /session", 200, json!({ "id": "ses_1" }));
    fake.answer("GET /permission", 200, json!([]));
    fake.answer("GET /question", 200, json!([]));
    fake.answer("GET /session/ses_1/message", 200, json!([]));
    let models = json!({
        "m": { "limit": { "context": 1000 }, "cost": { "input": 5, "output": 20 } },
        "small": { "cost": { "input": 1, "output": 4 } },
    });
    fake.answer(
        "GET /config/providers",
        200,
        json!({ "providers": [{ "id": "p", "models": models }] }),
    );
    let served = fake.clone();
    let app = Router::new().fallback(move |method, uri, headers, body| {
        serve(served.clone(), method, uri, headers, body)
    });
    tokio::spawn(async move { axum::serve(listener, app).await });
    let script = format!(
        "#!/bin/sh\n[ \"$1\" = serve ] || {{ echo ran-once; exit 0; }}\n\
         echo \"$OPENCODE_PERMISSION\" > \"$0.asks\"\n\
         echo \"$OPENCODE_CONFIG_CONTENT\" > \"$0.config\"\n\
         echo 'opencode server listening on {base}'\nexec sleep 60\n"
    );
    let f = provider_fixture("opencode", "p/m", &script, runtime_mode);
    (f, fake)
}

async fn prompted(f: &Fixture, fake: &Fake, times: usize) {
    f.wait("the prompt", |_| {
        fake.got("POST /session/ses_1/prompt_async").len() == times
    })
    .await;
}

async fn respond(f: &Fixture, mut command: Value) {
    command["commandId"] = json!(uuid::Uuid::new_v4().to_string());
    command["threadId"] = json!(THREAD);
    command["createdAt"] = json!(now_iso());
    dispatch_command(f.state.clone(), command).await.unwrap();
}

/// What the assistant said, by message.
fn said(f: &Fixture) -> Vec<String> {
    let db = f.state.db.as_ref().unwrap().lock().unwrap();
    let messages = db.list_thread_messages_json(THREAD).unwrap();
    let messages = messages.iter().filter(|m| m["role"] == "assistant");
    let text = |message: &Value| message["text"].as_str().unwrap().to_string();
    messages.map(text).collect()
}

async fn ended(f: &Fixture, turns: usize) -> Value {
    f.wait("the end", |f| f.turns_completed() == turns).await;
    f.payloads("turn.completed").pop().unwrap()
}

#[tokio::test]
async fn a_chosen_window_starts_the_server_with_it() {
    let (f, fake) = opencode("full-access").await;
    let models = json!({ "m": { "limit": { "context": 1_000_000, "output": 64_000 } } });
    let providers = json!({ "providers": [{ "id": "p", "models": models }] });
    fake.answer("GET /config/providers", 200, providers);
    let chosen = json!({ "provider": "opencode", "model": "p/m",
        "options": { "contextWindow": "200k" } });
    f.send("hello", json!({ "modelSelection": chosen })).await;
    prompted(&f, &fake, 1).await;
    let config = std::fs::read_to_string(format!("{}.config", f.cli.display())).unwrap();
    let config: Value = serde_json::from_str(&config).unwrap();
    assert_eq!(
        config["provider"]["p"]["models"]["m"]["limit"],
        json!({ "context": 200_000, "output": 64_000 })
    );
    fake.reply("msg_2", "hi");
    f.wait("the end", |f| f.turns_completed() == 1).await;
}

#[tokio::test]
async fn a_turn_streams_and_the_next_one_continues_it() {
    let (f, fake) = opencode("full-access").await;
    f.send("hello", json!({})).await;
    prompted(&f, &fake, 1).await;
    let prompt = fake.got("POST /session/ses_1/prompt_async").remove(0);
    assert_eq!(prompt["agent"], "build");
    assert_eq!(
        prompt["model"],
        json!({ "providerID": "p", "modelID": "m" })
    );
    let text = prompt["parts"][0]["text"].as_str().unwrap();
    assert!(text.ends_with("hello") && text.len() > "hello".len());
    let tools = fake.got("POST /mcp").remove(0);
    assert_eq!(tools["name"], "saint");
    let token = tools["config"]["headers"]["Authorization"].as_str();
    assert!(token.unwrap().starts_with("Bearer "));
    let allow = json!([{ "permission": "*", "pattern": "*", "action": "allow" }]);
    assert_eq!(fake.got("POST /session")[0]["permission"], allow);

    fake.status("busy");
    fake.message(json!({ "id": "msg_1", "role": "user" }));
    fake.part(
        "ses_1",
        json!({ "id": "prt_0", "messageID": "msg_1", "type": "text", "text": "hello" }),
    );
    // A part may come before its message.
    let part =
        |text: &str| json!({ "id": "prt_1", "messageID": "msg_2", "type": "text", "text": text });
    fake.part("ses_1", part("one "));
    fake.message(json!({ "id": "msg_2", "role": "assistant" }));
    fake.event(
        "message.part.delta",
        json!({ "sessionID": "ses_1", "messageID": "msg_2", "partID": "prt_1", "field": "text", "delta": "two" }),
    );
    fake.part("ses_1", part("one two"));
    let call = |status: &str| {
        json!({ "id": "prt_2", "messageID": "msg_2", "type": "tool", "tool": "bash", "callID": "c1",
            "state": { "status": status, "input": { "command": "ls" }, "output": "out" } })
    };
    fake.part("ses_1", call("pending"));
    fake.part("ses_1", call("completed"));
    fake.message(json!({
        "id": "msg_2", "role": "assistant", "finish": "tool-calls", "cost": 0.5,
        "tokens": { "input": 10, "output": 5, "reasoning": 1, "cache": { "read": 4, "write": 0 } },
    }));
    // Idle between a tool and the next step does not end the turn.
    fake.status("idle");
    fake.reply("msg_3", "done");
    let end = ended(&f, 1).await;
    assert_eq!(end["state"], "completed");
    assert_eq!(end["totalCostUsd"], 0.5);
    assert_eq!(said(&f), ["one two", "done"]);
    assert_eq!(f.payloads("tool.completed").len(), 1);
    let usage = f.payloads("context-window.updated").pop().unwrap();
    assert_eq!(usage["usedTokens"], 20);
    assert_eq!(usage["maxTokens"], 1000);

    let session = json!({ "id": "ses_1", "permission": allow });
    fake.answer("GET /session/ses_1", 200, session);
    fake.answer(
        "GET /session/ses_1/message",
        200,
        json!([{ "info": { "id": "msg_3" }, "parts": [] }]),
    );
    f.send("again", json!({})).await;
    prompted(&f, &fake, 2).await;
    fake.message(json!({ "id": "msg_3", "role": "assistant" }));
    fake.part(
        "ses_1",
        json!({ "id": "prt_9", "messageID": "msg_3", "type": "text", "text": "stale" }),
    );
    fake.reply("msg_4", "more");
    ended(&f, 2).await;
    assert_eq!(fake.got("POST /session").len(), 1);
    assert!(fake.got("PATCH /session/ses_1").is_empty());
    assert_eq!(said(&f), ["one two", "done", "more"]);
    let prompt = fake.got("POST /session/ses_1/prompt_async").remove(1);
    assert_eq!(prompt["parts"][0]["text"], "again");
}

#[tokio::test]
async fn the_user_approves_and_answers_for_subagents_too() {
    let (f, fake) = opencode("approval-required").await;
    f.send("go", json!({})).await;
    prompted(&f, &fake, 1).await;
    let asks = std::fs::read_to_string(format!("{}.asks", f.cli.display())).unwrap();
    assert_eq!(asks.trim(), r#"{"*":"ask"}"#);
    assert_eq!(
        fake.got("POST /session")[0]["permission"][0]["action"],
        "ask"
    );

    fake.status("busy");
    fake.event(
        "permission.asked",
        json!({ "id": "per_1", "sessionID": "ses_child", "permission": "bash", "patterns": ["rm x"], "always": ["rm *"] }),
    );
    f.wait("card", |f| f.payloads("approval.requested").len() == 1)
        .await;
    let card = f.payloads("approval.requested").remove(0);
    assert_eq!(card["requestType"], "command_execution_approval");
    assert_eq!(card["detail"], "rm x");
    respond(&f, json!({ "type": "thread.approval.respond", "requestId": card["requestId"], "decision": "acceptForSession" })).await;
    f.wait("grant", |_| !fake.got("PATCH /session/ses_1").is_empty())
        .await;
    assert_eq!(
        fake.got("POST /permission/per_1/reply"),
        [json!({ "reply": "always" })]
    );
    assert_eq!(
        fake.got("PATCH /session/ses_1"),
        [json!({ "permission": [{ "permission": "bash", "pattern": "rm *", "action": "allow" }] })]
    );

    fake.event(
        "question.asked",
        json!({ "id": "que_1", "sessionID": "ses_1", "questions": [
            { "header": "DB", "question": "Which?", "options": [{ "label": "A", "description": "a" }] },
        ] }),
    );
    f.wait("question", |f| {
        f.payloads("user-input.requested").len() == 1
    })
    .await;
    let card = f.payloads("user-input.requested").remove(0);
    let id = card["questions"][0]["id"].as_str().unwrap();
    respond(&f, json!({ "type": "thread.user-input.respond", "requestId": card["requestId"], "answers": { id: "A" } })).await;
    f.wait("answer", |_| {
        !fake.got("POST /question/que_1/reply").is_empty()
    })
    .await;
    assert_eq!(
        fake.got("POST /question/que_1/reply"),
        [json!({ "answers": [["A"]] })]
    );
    fake.reply("msg_1", "ok");
    assert_eq!(ended(&f, 1).await["state"], "completed");
    assert_eq!(f.payloads("approval.resolved").len(), 1);
    assert_eq!(f.payloads("user-input.resolved").len(), 1);
}

#[tokio::test]
async fn a_planning_turn_refuses_tools_and_proposes_the_plan() {
    let (f, fake) = opencode("full-access").await;
    f.send("plan it", json!({ "interactionMode": "plan" }))
        .await;
    prompted(&f, &fake, 1).await;
    let prompt = fake.got("POST /session/ses_1/prompt_async").remove(0);
    assert_eq!(prompt["agent"], "plan");
    assert_eq!(
        fake.got("POST /session")[0]["permission"][0]["action"],
        "deny"
    );
    fake.status("busy");
    fake.event(
        "permission.asked",
        json!({ "id": "per_1", "sessionID": "ses_1", "permission": "bash", "patterns": ["ls"] }),
    );
    f.wait("refusal", |_| {
        !fake.got("POST /permission/per_1/reply").is_empty()
    })
    .await;
    assert_eq!(
        fake.got("POST /permission/per_1/reply"),
        [json!({ "reply": "reject" })]
    );
    fake.reply("msg_1", "<proposed_plan>\n# Do it\n</proposed_plan>");
    ended(&f, 1).await;
    assert!(f.payloads("approval.requested").is_empty());
    let db = f.state.db.as_ref().unwrap().lock().unwrap();
    let plans = db.list_thread_proposed_plans_json(THREAD).unwrap();
    assert_eq!(plans.len(), 1);
}

#[tokio::test]
async fn interrupting_stops_the_session() {
    let (f, fake) = opencode("full-access").await;
    f.send("go", json!({})).await;
    prompted(&f, &fake, 1).await;
    fake.status("busy");
    respond(&f, json!({ "type": "thread.turn.interrupt" })).await;
    assert_eq!(ended(&f, 1).await["state"], "interrupted");
    assert_eq!(fake.got("POST /session/ses_1/abort").len(), 1);
}

#[tokio::test]
async fn a_command_and_a_message_after_a_stop_name_the_cut_off_call() {
    let (f, fake) = opencode("full-access").await;
    fake.answer("GET /command", 200, json!([{ "name": "review" }]));
    fake.answer("GET /session/ses_1", 200, json!({ "id": "ses_1" }));
    f.send("go", json!({})).await;
    prompted(&f, &fake, 1).await;
    fake.status("busy");
    fake.message(json!({ "id": "msg_0", "role": "assistant" }));
    let state = json!({ "status": "running", "input": { "command": "deploy it" } });
    fake.part(
        "ses_1",
        json!({ "id": "prt_t", "messageID": "msg_0", "type": "tool", "callID": "c1", "tool": "bash", "state": state }),
    );
    f.wait("the call", |f| !f.payloads("tool.updated").is_empty())
        .await;
    respond(&f, json!({ "type": "thread.turn.interrupt" })).await;
    ended(&f, 1).await;

    f.send("/review the diff", json!({})).await;
    let command = "POST /session/ses_1/command";
    f.wait("the command", |_| fake.got(command).len() == 1)
        .await;
    let sent = fake.got(command).remove(0);
    assert_eq!(sent["arguments"], "the diff");
    let file = sent["parts"][0]["url"].as_str().unwrap();
    let file = file.strip_prefix("data:text/plain;base64,").unwrap();
    let file = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, file).unwrap();
    let file = String::from_utf8(file).unwrap();
    assert!(file.contains("- bash: deploy it\n"), "{file}");
    fake.reply("msg_1", "fine");
    ended(&f, 2).await;

    f.send("go on", json!({})).await;
    prompted(&f, &fake, 2).await;
    let sent = fake.got("POST /session/ses_1/prompt_async").remove(1);
    let text = sent["parts"][0]["text"].as_str().unwrap();
    assert!(text.contains("- bash: deploy it\n") && text.ends_with("go on"), "{text}");
    fake.reply("msg_2", "ok");
    ended(&f, 3).await;
}

#[tokio::test]
async fn errors_and_lost_sessions_fail_the_turn() {
    let (f, fake) = opencode("full-access").await;
    f.send("go", json!({})).await;
    prompted(&f, &fake, 1).await;
    fake.status("busy");
    let error = |name: &str, message: &str| json!({ "sessionID": "ses_1", "error": { "name": name, "data": { "message": message } } });
    fake.event("session.error", error("ContextOverflowError", "too long"));
    f.wait("compaction", |f| {
        f.payloads("context-compaction").len() == 1
    })
    .await;
    fake.event("session.error", error("APIError", "no credit"));
    let end = ended(&f, 1).await;
    assert_eq!(end["errorMessage"], "no credit");

    // The session is gone: starting over would silently lose the conversation.
    let gone = json!({ "name": "NotFoundError", "data": { "message": "Session not found" } });
    fake.answer("GET /session/ses_1", 404, gone);
    f.send("again", json!({})).await;
    let end = ended(&f, 2).await;
    let message = end["errorMessage"].as_str().unwrap();
    assert!(message.contains("could not resume"), "{message}");
    assert_eq!(fake.got("POST /session").len(), 1);
}

#[tokio::test]
async fn only_a_free_turn_falls_back_to_the_plain_cli() {
    let old_cli = "#!/bin/sh\n[ \"$1\" = serve ] && exit 1\necho ran-once\n";
    let (f, _fake) = opencode("full-access").await;
    std::fs::write(&f.cli, old_cli).unwrap();
    f.send("go", json!({})).await;
    assert_eq!(ended(&f, 1).await["state"], "completed");
    assert_eq!(said(&f), ["ran-once\n"]);

    let (f, _fake) = opencode("approval-required").await;
    std::fs::write(&f.cli, old_cli).unwrap();
    f.send("go", json!({})).await;
    let end = ended(&f, 1).await;
    assert_eq!(end["state"], "failed");
    assert!(said(&f).iter().all(|text| !text.contains("ran-once")));
}

#[tokio::test]
async fn an_external_server_gets_no_credential_and_no_subagents() {
    let (f, fake) = opencode("approval-required").await;
    let opencode = json!({ "binaryPath": f.cli, "serverUrl": fake.base, "serverPassword": "p" });
    let settings = json!({ "providers": { "opencode": opencode } });
    std::fs::write(&f.state.config.settings_path, settings.to_string()).unwrap();
    fake.answer("GET /session/ses_other", 200, json!({ "id": "ses_other" }));
    f.send("go", json!({})).await;
    prompted(&f, &fake, 1).await;
    assert!(fake.got("POST /mcp").is_empty());
    let session = fake.got("POST /session").remove(0);
    let rules = session["permission"].as_array().unwrap();
    assert_eq!(rules.last().unwrap()["permission"], "task");
    assert_eq!(rules.last().unwrap()["action"], "deny");
    // Another client's session is none of the thread's business.
    fake.event(
        "permission.asked",
        json!({ "id": "per_1", "sessionID": "ses_other", "permission": "bash", "patterns": ["ls"] }),
    );
    fake.reply("msg_1", "ok");
    assert_eq!(ended(&f, 1).await["state"], "completed");
    assert!(f.payloads("approval.requested").is_empty());
    assert!(!std::path::Path::new(&format!("{}.asks", f.cli.display())).exists());
}

#[tokio::test]
async fn a_command_of_opencode_runs_as_one() {
    let (f, fake) = opencode("full-access").await;
    fake.answer("GET /command", 200, json!([{ "name": "review" }]));
    f.send("/review the diff", json!({})).await;
    let command = "POST /session/ses_1/command";
    f.wait("the command", |_| fake.got(command).len() == 1)
        .await;
    let sent = fake.got(command).remove(0);
    assert_eq!(sent["command"], "review");
    assert_eq!(sent["arguments"], "the diff");
    assert_eq!(sent["model"], "p/m");
    fake.reply("msg_1", "fine");
    ended(&f, 1).await;
    assert_eq!(said(&f), ["fine"]);

    // One it does not know is what the user says.
    fake.answer("GET /session/ses_1", 200, json!({ "id": "ses_1" }));
    f.send("/etc/hosts is empty", json!({})).await;
    prompted(&f, &fake, 1).await;
    fake.reply("msg_2", "so it is");
    ended(&f, 2).await;

    let refusal = json!({ "data": { "message": "bad template" } });
    fake.answer(command, 400, refusal);
    f.send("/review", json!({})).await;
    let end = ended(&f, 3).await;
    assert_eq!(end["errorMessage"], "bad template (HTTP 400)");
}

// ---------------------------------------------------------------------------
// Version 2 of the protocol, with the events a real 2.6.6 server sends
// ---------------------------------------------------------------------------

const PROMPT_V2: &str = "POST /api/session/ses_1/prompt";

impl Fake {
    fn v2(&self, kind: &str, session: &str, data: Value) {
        let mut data = data;
        data["sessionID"] = json!(session);
        let event = json!({ "id": "evt", "created": 1, "type": kind, "data": data });
        self.events.send(event).unwrap();
    }

    /// A whole answer without its end.
    fn step(&self, message: &str, said: &str) {
        let of = |data: Value| {
            let mut data = data;
            data["assistantMessageID"] = json!(message);
            data
        };
        let model = json!({ "providerID": "p", "id": "m" });
        self.v2(
            "session.step.started",
            "ses_1",
            of(json!({ "model": model })),
        );
        self.v2("session.text.started", "ses_1", of(json!({ "ordinal": 0 })));
        let (first, rest) = said.split_at(1);
        for delta in [first, rest] {
            let delta = of(json!({ "ordinal": 0, "delta": delta }));
            self.v2("session.text.delta", "ses_1", delta);
        }
        let whole = of(json!({ "ordinal": 0, "text": said }));
        self.v2("session.text.ended", "ses_1", whole);
        let tokens =
            json!({ "input": 10, "output": 5, "reasoning": 1, "cache": { "read": 4, "write": 0 } });
        let ended = of(json!({ "finish": "stop", "cost": 0.5, "tokens": tokens }));
        self.v2("session.step.ended", "ses_1", ended);
    }

    fn tool(&self, session: &str, name: &str, metadata: Value) {
        let call = json!({ "assistantMessageID": "msg_t", "id": "c1" });
        let with = |key: &str, value: Value| {
            let mut data = call.clone();
            data[key] = value;
            data
        };
        self.v2(
            "session.tool.input.started",
            session,
            with("name", json!(name)),
        );
        self.v2(
            "session.tool.called",
            session,
            with("input", json!({ "command": "ls" })),
        );
        let mut done = with("metadata", metadata);
        done["content"] = json!([{ "type": "text", "text": "out" }]);
        self.v2("session.tool.success", session, done);
    }
}

async fn opencode_v2(runtime_mode: &str) -> (Fixture, Arc<Fake>) {
    let (f, fake) = opencode(runtime_mode).await;
    let info = json!({ "version": "2.6.6", "pid": 1, "urls": [] });
    fake.answer("GET /api/info", 200, info);
    fake.answer(
        "POST /api/session",
        200,
        json!({ "data": { "id": "ses_1" } }),
    );
    let connected = json!([{ "name": "saint", "status": { "status": "connected" } }]);
    fake.answer("GET /api/mcp", 200, json!({ "data": connected }));
    let model =
        json!({ "id": "m", "providerID": "p", "enabled": true, "limit": { "context": 1000 } });
    fake.answer("GET /api/model", 200, json!({ "data": [model] }));
    fake.answer(
        "GET /api/provider",
        200,
        json!({ "data": [{ "id": "p", "name": "P" }] }),
    );
    (f, fake)
}

async fn prompted_v2(f: &Fixture, fake: &Fake, times: usize) {
    f.wait("the prompt", |_| fake.got(PROMPT_V2).len() == times)
        .await;
}

#[tokio::test]
async fn version_2_streams_a_turn_and_continues_it() {
    let (f, fake) = opencode_v2("full-access").await;
    f.send("hello", json!({})).await;
    prompted_v2(&f, &fake, 1).await;
    let prompt = fake.got(PROMPT_V2).remove(0);
    assert!(prompt["text"].as_str().unwrap().ends_with("hello"));
    assert_eq!(
        fake.got("POST /api/session/ses_1/model"),
        [json!({ "model": { "providerID": "p", "id": "m" } })]
    );
    assert_eq!(
        fake.got("POST /api/session/ses_1/agent"),
        [json!({ "agent": "build" })]
    );
    let tools = fake.got("PUT /api/experimental/mcp/saint").remove(0);
    let token = tools["config"]["headers"]["Authorization"].as_str();
    assert!(token.unwrap().starts_with("Bearer "));
    let allow = json!([{ "action": "*", "resource": "*", "effect": "allow" }]);
    assert_eq!(fake.got("POST /api/session")[0]["permissions"], allow);

    fake.v2("session.execution.started", "ses_1", json!({}));
    fake.tool(
        "ses_1",
        "shell",
        json!({ "status": "completed", "exit": 0 }),
    );
    fake.step("msg_u", "one two");
    fake.v2("session.execution.succeeded", "ses_1", json!({}));
    let end = ended(&f, 1).await;
    assert_eq!(end["state"], "completed");
    assert_eq!(end["totalCostUsd"], 0.5);
    assert_eq!(said(&f), ["one two"]);
    let tool = f.payloads("tool.completed").remove(0);
    assert_eq!(tool["itemType"], "command_execution");
    let usage = f.payloads("context-window.updated").pop().unwrap();
    assert_eq!(usage["usedTokens"], 20);
    assert_eq!(usage["maxTokens"], 1000);

    let session = json!({ "id": "ses_1", "permissions": allow });
    fake.answer("GET /api/session/ses_1", 200, json!({ "data": session }));
    fake.answer(
        "GET /api/session/ses_1/message",
        200,
        json!({ "data": [{ "id": "msg_u", "type": "idle" }] }),
    );
    f.send("again", json!({})).await;
    prompted_v2(&f, &fake, 2).await;
    fake.v2("session.execution.started", "ses_1", json!({}));
    fake.step("msg_v", "more");
    fake.v2("session.execution.succeeded", "ses_1", json!({}));
    ended(&f, 2).await;
    assert_eq!(said(&f), ["one two", "more"]);
    assert_eq!(fake.got("POST /api/session").len(), 1);
    assert!(fake.got("PATCH /api/session/ses_1").is_empty());
}

#[tokio::test]
async fn version_2_waits_for_subagents_and_keeps_an_approval_in_the_session() {
    let (f, fake) = opencode_v2("approval-required").await;
    f.send("go", json!({})).await;
    prompted_v2(&f, &fake, 1).await;
    fake.v2("session.execution.started", "ses_1", json!({}));
    fake.v2("session.created", "ses_c", json!({ "parentID": "ses_1" }));
    let works = json!({ "sessionID": "ses_c", "status": "running" });
    fake.tool("ses_1", "subagent", works);
    fake.v2("session.execution.started", "ses_c", json!({}));
    fake.step("msg_1", "it works on that");
    // The session rests, but the turn goes on.
    fake.v2("session.execution.succeeded", "ses_1", json!({}));
    fake.v2(
        "permission.asked",
        "ses_c",
        json!({ "id": "per_1", "action": "shell", "resources": ["rm x"], "save": ["rm *"] }),
    );
    f.wait("card", |f| f.payloads("approval.requested").len() == 1)
        .await;
    assert_eq!(f.turns_completed(), 0);
    let card = f.payloads("approval.requested").remove(0);
    assert_eq!(card["requestType"], "command_execution_approval");
    respond(&f, json!({ "type": "thread.approval.respond", "requestId": card["requestId"], "decision": "acceptForSession" })).await;
    f.wait("grant", |_| {
        !fake.got("PATCH /api/session/ses_c").is_empty()
    })
    .await;
    // `always` would hold for every session of the project.
    assert_eq!(
        fake.got("POST /api/session/ses_c/permission/per_1/reply"),
        [json!({ "decision": "once" })]
    );
    let kept = fake.got("PATCH /api/session/ses_1").remove(0);
    let kept = kept["permissions"].as_array().unwrap();
    assert_eq!(kept[0]["effect"], "ask");
    let grant = json!({ "action": "shell", "resource": "rm *", "effect": "allow" });
    assert_eq!(*kept.last().unwrap(), grant);

    fake.v2("session.execution.succeeded", "ses_c", json!({}));
    let result = json!({ "source": "subagent", "childID": "ses_c", "state": "completed" });
    let item = json!({ "type": "synthetic", "payload": { "metadata": result } });
    fake.v2(
        "session.inbox.enqueued",
        "ses_1",
        json!({ "inboxID": "i1", "item": item }),
    );
    fake.v2("session.execution.started", "ses_1", json!({}));
    fake.v2(
        "session.inbox.delivered",
        "ses_1",
        json!({ "inboxID": "i1" }),
    );
    fake.step("msg_2", "done");
    fake.v2("session.execution.succeeded", "ses_1", json!({}));
    assert_eq!(ended(&f, 1).await["state"], "completed");
    assert_eq!(said(&f), ["it works on that", "done"]);
}

#[tokio::test]
async fn version_2_asks_with_forms_and_a_refusal_ends_the_turn() {
    let (f, fake) = opencode_v2("approval-required").await;
    f.send("go", json!({})).await;
    prompted_v2(&f, &fake, 1).await;
    fake.v2("session.execution.started", "ses_1", json!({}));
    let form = |id: &str| {
        json!({ "form": { "id": id, "sessionID": "ses_1", "title": "Questions", "fields": [
            { "key": "q0", "type": "string", "title": "DB", "description": "Which?",
              "options": [{ "value": "a", "label": "A", "description": "a" }] },
        ] } })
    };
    fake.v2("form.created", "ses_1", form("frm_1"));
    let asked = |f: &Fixture, times: usize| f.payloads("user-input.requested").len() == times;
    f.wait("question", |f| asked(f, 1)).await;
    let card = f.payloads("user-input.requested").remove(0);
    let id = card["questions"][0]["id"].as_str().unwrap();
    respond(&f, json!({ "type": "thread.user-input.respond", "requestId": card["requestId"], "answers": { id: "A" } })).await;
    let reply = "POST /api/session/ses_1/form/frm_1/reply";
    f.wait("answer", |_| !fake.got(reply).is_empty()).await;
    assert_eq!(fake.got(reply), [json!({ "answer": { "q0": "a" } })]);

    fake.v2(
        "permission.asked",
        "ses_1",
        json!({ "id": "per_1", "action": "edit", "resources": ["x"] }),
    );
    f.wait("card", |f| f.payloads("approval.requested").len() == 1)
        .await;
    let card = f.payloads("approval.requested").remove(0);
    respond(&f, json!({ "type": "thread.approval.respond", "requestId": card["requestId"], "decision": "decline" })).await;
    let reply = "POST /api/session/ses_1/permission/per_1/reply";
    f.wait("refusal", |_| !fake.got(reply).is_empty()).await;
    assert_eq!(fake.got(reply), [json!({ "decision": "reject" })]);
    fake.v2(
        "session.execution.interrupted",
        "ses_1",
        json!({ "reason": "user" }),
    );
    assert_eq!(ended(&f, 1).await["state"], "completed");
}

#[tokio::test]
async fn version_2_reports_failures_and_can_be_stopped() {
    let (f, fake) = opencode_v2("full-access").await;
    f.send("go", json!({})).await;
    prompted_v2(&f, &fake, 1).await;
    fake.v2("session.execution.started", "ses_1", json!({}));
    let error = json!({ "type": "provider.no-route", "message": "Model unavailable: p/m" });
    fake.v2(
        "session.execution.failed",
        "ses_1",
        json!({ "error": error }),
    );
    let end = ended(&f, 1).await;
    assert_eq!(end["errorMessage"], "Model unavailable: p/m");

    fake.answer(
        "GET /api/session/ses_1",
        200,
        json!({ "data": { "id": "ses_1" } }),
    );
    let before = fake.got("POST /api/session/ses_1/interrupt").len();
    f.send("again", json!({})).await;
    prompted_v2(&f, &fake, 2).await;
    fake.v2("session.execution.started", "ses_1", json!({}));
    respond(&f, json!({ "type": "thread.turn.interrupt" })).await;
    assert_eq!(ended(&f, 2).await["state"], "interrupted");
    let stops = fake.got("POST /api/session/ses_1/interrupt").len();
    assert_eq!(stops, before + 1);
}

#[tokio::test]
async fn version_2_reads_messages_midway_and_gives_back_the_rest() {
    let (f, fake) = opencode_v2("full-access").await;
    let message = |text: &str| {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        let messages = db.list_thread_messages_json(THREAD).unwrap();
        messages.into_iter().find(|m| m["text"] == text).unwrap()
    };
    f.send("go", json!({})).await;
    prompted_v2(&f, &fake, 1).await;
    fake.v2("session.execution.started", "ses_1", json!({}));
    let named = |id: &str| json!({ "data": { "id": id } });
    fake.answer(PROMPT_V2, 200, named("msg_a"));
    f.send("midway", json!({ "intoLiveTurn": true })).await;
    prompted_v2(&f, &fake, 2).await;
    assert_eq!(fake.got(PROMPT_V2)[1]["delivery"], "steer");
    assert_eq!(message("midway")["waiting"], true);
    // The step before it ends, but the session still has something to read.
    fake.v2("session.execution.succeeded", "ses_1", json!({}));
    fake.v2("session.execution.started", "ses_1", json!({}));
    fake.v2("session.inbox.delivered", "ses_1", json!({ "inboxID": "msg_a" }));
    f.wait("the read", |_| message("midway")["readAt"].is_string()).await;
    assert_eq!(f.turns_completed(), 0);

    // What it did not read is taken back, so only Saint's queue still has it.
    fake.answer(PROMPT_V2, 200, named("msg_b"));
    f.send("later", json!({ "intoLiveTurn": true })).await;
    prompted_v2(&f, &fake, 3).await;
    let unread = json!([{ "id": "msg_b", "type": "user", "payload": { "text": "later" } }]);
    fake.answer("GET /api/session/ses_1/inbox", 200, json!({ "data": unread }));
    fake.answer("GET /api/session/ses_1", 200, json!({ "data": { "id": "ses_1" } }));
    let id = message("later")["id"].clone();
    respond(&f, json!({ "type": "thread.message.send-now", "messageId": id })).await;
    assert_eq!(ended(&f, 1).await["state"], "interrupted");
    assert_eq!(fake.got("DELETE /api/session/ses_1/inbox/msg_b").len(), 1);
    prompted_v2(&f, &fake, 4).await;
    fake.v2("session.execution.started", "ses_1", json!({}));
    fake.step("msg_v", "done");
    fake.v2("session.execution.succeeded", "ses_1", json!({}));
    assert_eq!(ended(&f, 2).await["state"], "completed");
    assert!(message("later")["waiting"].is_null() && message("later")["turnId"].is_string());
}

#[tokio::test]
async fn version_2_runs_its_commands() {
    let (f, fake) = opencode_v2("full-access").await;
    fake.answer(
        "GET /api/command",
        200,
        json!({ "data": [{ "name": "review" }] }),
    );
    f.send("/review the diff", json!({})).await;
    let command = "POST /api/session/ses_1/command";
    f.wait("the command", |_| fake.got(command).len() == 1)
        .await;
    let sent = fake.got(command).remove(0);
    assert_eq!(sent["name"], "review");
    assert_eq!(sent["text"], "the diff");
    fake.v2("session.execution.started", "ses_1", json!({}));
    fake.step("msg_1", "fine");
    fake.v2("session.execution.succeeded", "ses_1", json!({}));
    ended(&f, 1).await;
    assert_eq!(said(&f), ["fine"]);
}

#[tokio::test]
async fn an_idle_conversation_is_compacted_and_an_existing_one_imported() {
    use crate::rpc::project_import::{compact_thread, import_thread};
    let (f, fake) = opencode("full-access").await;
    let folder = f.root.join("ws").to_string_lossy().to_string();
    let now = now_iso();
    let project = |db: &saint_sqlite::SqliteStore| {
        db.upsert_project(
            "p-1", "project", "P", &folder, None, "[]", false, None, &now, &now,
        )
    };
    project(&f.state.db.as_ref().unwrap().lock().unwrap()).unwrap();
    let message = |id: &str, role: &str, parts: Value, at: u64| json!({ "info": { "id": id, "role": role, "time": { "created": at } }, "parts": parts });
    let texts = |text: &str| json!([{ "type": "text", "text": text }]);
    let mut summary = message("m3", "assistant", texts("a summary"), 1_797_000_002_000);
    summary["info"]["summary"] = json!(true);
    let saved = json!([
        message(
            "m1",
            "user",
            json!([{ "type": "text", "text": "ask" }, { "type": "text", "text": "hidden", "synthetic": true }]),
            1_797_000_000_000
        ),
        message("m2", "assistant", texts("answer"), 1_797_000_001_000),
        summary,
    ]);
    fake.answer("GET /session/ses_1/message", 200, saved);
    let elsewhere = json!({ "id": "ses_1", "directory": "/elsewhere" });
    fake.answer("GET /session/ses_1", 200, elsewhere);
    let wanted = json!({ "threadId": THREAD, "externalId": "ses_1" });
    let refused = import_thread(&f.state, &wanted).await.unwrap_err();
    assert!(refused.message.contains("another folder"), "{refused:?}");
    let session = json!({ "id": "ses_1", "directory": folder });
    fake.answer("GET /session/ses_1", 200, session);
    import_thread(&f.state, &wanted).await.unwrap();
    assert_eq!(said(&f), ["answer"]);

    compact_thread(&f.state, THREAD, true).await.unwrap();
    let model = json!({ "providerID": "p", "modelID": "m" });
    assert_eq!(fake.got("POST /session/ses_1/summarize"), [model]);
    assert_eq!(f.payloads("context-compaction").len(), 1);
    super::super::idle_compaction::compact(&f.state, THREAD)
        .await
        .unwrap();
    assert_eq!(fake.got("POST /session/ses_1/summarize").len(), 2);
    assert_eq!(f.payloads("context-compaction").len(), 2);
    assert!(!f.state.turn_runtime.is_occupied(THREAD));
    let failed = json!([{ "info": { "error": { "data": { "message": "too long" } } } }]);
    fake.answer("GET /session/ses_1/message", 200, failed);
    let refused = compact_thread(&f.state, THREAD, true).await.unwrap_err();
    assert!(refused.message.contains("too long"), "{refused:?}");
    assert_eq!(f.payloads("context-compaction").len(), 2);
}

/// Titles, recaps and commit texts may come from an OpenCode model.
#[tokio::test]
async fn a_model_writes_texts_without_tools_or_a_session_left() {
    let (f, fake) = opencode("full-access").await;
    let answer = |said: &str| {
        fake.answer(
            "GET /session/ses_1/message",
            200,
            json!([{ "info": { "id": "m", "role": "assistant" },
                     "parts": [{ "type": "text", "text": said }] }]),
        );
    };
    let ask = || async {
        let wanted = json!({
            "textGenerationModelSelection": { "provider": "opencode", "model": "p/m",
                "options": { "variant": "high" } },
            "previousRecap": "", "newMaterial": "x", "currentState": {},
        });
        crate::rpc::text_generation::generate(&f.state, "server.generateThreadRecap", &wanted).await
    };
    answer("Here it is {ok}:\n```json\n{\"recap\": \"Done {so far}\"}\n```");
    assert_eq!(ask().await.unwrap(), json!({ "recap": "Done {so far}" }));
    let session = fake.got("POST /session").remove(0);
    assert_eq!(session["title"], "Saint recap");
    let deny = json!([{ "permission": "*", "pattern": "*", "action": "deny" }]);
    assert_eq!(session["permission"], deny);
    let prompt = fake.got("POST /session/ses_1/message").remove(0);
    assert_eq!(prompt["variant"], "high");
    assert_eq!(prompt["model"]["providerID"], "p");
    assert_eq!(fake.got("DELETE /session/ses_1").len(), 1);

    {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        let now = now_iso();
        for (id, role) in [("u", "user"), ("a", "assistant")] {
            db.upsert_thread_message_full(
                THREAD, id, None, role, "Tests?", false, None, None, None, "native", None, None,
                &now, &now,
            )
            .unwrap();
        }
    }
    answer(r#"{"suggestion": "Run the tests"}"#);
    let chat = json!({ "threadId": THREAD });
    let suggested = crate::rpc::prompt_suggestion::generate(&f.state, &chat).await;
    assert_eq!(suggested.unwrap()["suggestion"], "Run the tests");
    let asked = fake.got("POST /session/ses_1/message").pop().unwrap();
    assert_eq!(asked["model"]["modelID"], "small");
    assert!(asked["variant"].is_null());

    answer("I cannot do that.");
    let refused = ask().await.unwrap_err().message;
    assert_eq!(refused, "Invalid text generation result.");
    fake.answer(
        "GET /session/ses_1/message",
        200,
        json!([{ "info": { "id": "m", "role": "assistant",
                           "error": { "data": { "message": "No credit" } } }, "parts": [] }]),
    );
    assert_eq!(ask().await.unwrap_err().message, "No credit");
}

#[tokio::test]
async fn a_subagent_works_in_a_thread_of_its_own() {
    let (f, fake) = opencode("full-access").await;
    f.send("go", json!({})).await;
    prompted(&f, &fake, 1).await;
    fake.status("busy");
    fake.message(json!({ "id": "msg_2", "role": "assistant" }));
    let task = |status: &str| {
        json!({ "id": "prt_1", "messageID": "msg_2", "type": "tool", "tool": "task", "callID": "c1",
            "state": { "status": status, "output": "seven", "metadata": { "sessionId": "ses_kid" },
                "input": { "description": "Count", "subagent_type": "general", "prompt": "Count it" } } })
    };
    fake.part("ses_1", task("running"));
    let kid = |info: Value| {
        fake.event(
            "message.updated",
            json!({ "sessionID": "ses_kid", "info": info }),
        );
    };
    let part = |id: &str, message: &str, kind: &str, text: &str| {
        fake.part(
            "ses_kid",
            json!({ "id": id, "messageID": message, "type": kind, "text": text }),
        );
    };
    kid(json!({ "id": "msg_k1", "sessionID": "ses_kid", "role": "user" }));
    part("prt_k0", "msg_k1", "text", "Count it");
    // A part may come before its message.
    part("prt_k1", "msg_k2", "reasoning", "How many?");
    kid(json!({ "id": "msg_k2", "sessionID": "ses_kid", "role": "assistant" }));
    part("prt_k2", "msg_k2", "text", "I will ");
    fake.event(
        "message.part.delta",
        json!({ "sessionID": "ses_kid", "messageID": "msg_k2", "partID": "prt_k2", "field": "text", "delta": "count." }),
    );
    fake.part(
        "ses_kid",
        json!({ "id": "prt_k3", "messageID": "msg_k2", "type": "tool", "tool": "bash", "callID": "k1",
            "state": { "status": "completed", "input": { "command": "wc" }, "output": "7" } }),
    );
    part("prt_k4", "msg_k2", "text", "seven");
    let child = format!("subagent:{THREAD}:ses_kid");
    let working = |f: &Fixture| f.state_of(&child) == "running/running";
    f.wait("the subagent to run", working).await;
    fake.part("ses_1", task("completed"));
    let ready = |f: &Fixture| f.state_of(&child) == "ready/completed";
    f.wait("the subagent to end before its parent", ready).await;
    assert_eq!(f.state_of(THREAD), "running/running");
    fake.message(json!({ "id": "msg_2", "role": "assistant", "finish": "tool-calls" }));
    fake.reply("msg_3", "It is seven.");
    assert_eq!(ended(&f, 1).await["state"], "completed");

    assert_eq!(said(&f), ["It is seven."]);
    let db = f.state.db.as_ref().unwrap().lock().unwrap();
    let shell = db.get_thread_shell_json(&child).unwrap().unwrap();
    assert_eq!(shell["title"], "Count [general]");
    let messages = db.list_thread_messages_json(&child).unwrap();
    let texts: Vec<&str> = messages.iter().filter_map(|m| m["text"].as_str()).collect();
    assert_eq!(texts, ["Count it", "I will count.", "seven"]);
    let shown = db.list_thread_activities_json(&child).unwrap();
    let has = |words: &str| shown.iter().any(|row| row.to_string().contains(words));
    assert!(has("How many?") && has("wc"));
    let rows = db.list_thread_activities_json(THREAD).unwrap();
    assert!(rows.iter().all(|row| !row.to_string().contains("wc")));
    let states = rows.iter().filter_map(|row| {
        let data = &row["payload"]["data"];
        (data["receiverThreadId"] == "ses_kid")
            .then(|| data["agentStates"]["ses_kid"]["status"].as_str().unwrap())
    });
    assert_eq!(states.collect::<Vec<_>>(), ["running", "completed"]);
}

#[tokio::test]
async fn one_subagent_is_stopped_and_the_turn_goes_on() {
    let (f, fake) = opencode("full-access").await;
    f.send("go", json!({})).await;
    prompted(&f, &fake, 1).await;
    fake.status("busy");
    fake.message(json!({ "id": "msg_2", "role": "assistant" }));
    let task = |status: &str| {
        json!({ "id": "prt_1", "messageID": "msg_2", "type": "tool", "tool": "task", "callID": "c1",
            "state": { "status": status, "error": "Aborted", "metadata": { "sessionId": "ses_kid" },
                "input": { "description": "Count", "subagent_type": "general", "prompt": "Count it" } } })
    };
    fake.part("ses_1", task("running"));
    let child = format!("subagent:{THREAD}:ses_kid");
    let working = |f: &Fixture| f.state_of(&child) == "running/running";
    f.wait("the subagent to run", working).await;
    let stop = || {
        let id = uuid::Uuid::new_v4().to_string();
        let stop = json!({ "type": "thread.turn.interrupt", "commandId": id, "threadId": child, "createdAt": now_iso() });
        dispatch_command(f.state.clone(), stop)
    };
    // A stop OpenCode refuses changes nothing.
    fake.answer("POST /session/ses_kid/abort", 500, json!({ "message": "no" }));
    stop().await.unwrap();
    let aborts = |fake: &Fake| fake.got("POST /session/ses_kid/abort").len();
    f.wait("the refused stop", |_| aborts(&fake) == 1).await;
    assert_eq!(f.state_of(&child), "running/running");
    fake.answer("POST /session/ses_kid/abort", 200, json!(true));
    stop().await.unwrap();
    f.wait("the stop", |_| aborts(&fake) == 2).await;
    fake.part("ses_1", task("error"));
    let stopped = |f: &Fixture| f.state_of(&child) == "interrupted/interrupted";
    f.wait("the subagent to stop", stopped).await;
    assert!(fake.got("POST /session/ses_1/abort").is_empty());
    fake.message(json!({ "id": "msg_2", "role": "assistant", "finish": "tool-calls" }));
    fake.reply("msg_3", "Stopped it.");
    assert_eq!(ended(&f, 1).await["state"], "completed");
}

#[tokio::test]
async fn a_subagent_ends_with_the_turn_that_is_stopped() {
    let (f, fake) = opencode("full-access").await;
    f.send("go", json!({})).await;
    prompted(&f, &fake, 1).await;
    fake.status("busy");
    fake.message(json!({ "id": "msg_2", "role": "assistant" }));
    let task = json!({ "id": "prt_1", "messageID": "msg_2", "type": "tool", "tool": "task", "callID": "c1",
        "state": { "status": "running", "metadata": { "sessionId": "ses_kid" },
            "input": { "description": "Count", "subagent_type": "general", "prompt": "Count it" } } });
    fake.part("ses_1", task);
    let child = format!("subagent:{THREAD}:ses_kid");
    let working = |f: &Fixture| f.state_of(&child) == "running/running";
    f.wait("the subagent to run", working).await;
    respond(&f, json!({ "type": "thread.turn.interrupt" })).await;
    let stopped = |f: &Fixture| f.state_of(&child) == "interrupted/interrupted";
    f.wait("the subagent to stop", stopped).await;
}

#[tokio::test]
async fn a_server_that_stops_at_once_is_started_again() {
    let (f, fake) = opencode("full-access").await;
    let works = std::fs::read_to_string(&f.cli).unwrap();
    let first =
        "#!/bin/sh\n[ -e \"$0.tried\" ] || { touch \"$0.tried\"; echo locked >&2; exit 1; }\n";
    std::fs::write(&f.cli, works.replacen("#!/bin/sh\n", first, 1)).unwrap();
    f.send("hello", json!({})).await;
    prompted(&f, &fake, 1).await;
    fake.reply("msg_2", "hi");
    ended(&f, 1).await;
    assert_eq!(said(&f), ["hi"]);
}
