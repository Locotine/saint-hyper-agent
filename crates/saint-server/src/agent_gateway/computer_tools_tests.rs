//! The tools against a desktop app that answers on a real socket.
#![cfg(unix)]

use std::sync::{Arc, Mutex};

use base64::Engine as _;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;
use crate::agent_gateway::fast_file_tools_test_setup as setup;
use crate::computer::{host::Endpoint, Intent};

const FULL: &str = "t-1";
const ASKING: &str = "t-ro";
const SERVED: usize = 29;

const TURNS: [&str; 2] = [FULL, ASKING];

struct Host {
    state: Arc<AppState>,
    root: PathBuf,
    requests: Arc<Mutex<Vec<Value>>>,
    _dir: tempfile::TempDir,
}

fn turn(thread: &str) -> String {
    format!("{thread}:turn")
}

/// A server whose two threads run a turn that asked for Computer.
async fn host(answer: impl Fn(&Value) -> Value + Send + 'static) -> Host {
    let (state, _tmp, root) = setup();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let requests: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = requests.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let reply = answer(&request);
            seen.lock().unwrap().push(request);
            // `null` stands for an app that died before it answered.
            if !reply.is_null() {
                let reply = format!("{reply}\n");
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        }
    });
    let path = path.to_string_lossy().to_string();
    *state.computer.test_host.lock().unwrap() = Endpoint::new(path, "c".repeat(32));
    for thread in TURNS {
        activate(&state, thread);
        let (stop, _) = tokio::sync::oneshot::channel();
        let runtime = &state.turn_runtime;
        runtime
            .register_active_turn(&state, thread, &turn(thread), stop, None)
            .await;
    }
    Host {
        state,
        root,
        requests,
        _dir: dir,
    }
}

fn activate(state: &AppState, thread: &str) {
    let intent = Intent::of(&json!({}), "/computer-use look", None);
    state.computer.remember(&turn(thread), intent);
    assert!(state.computer.begin_turn(state, thread, &turn(thread)));
}

impl Host {
    async fn call(&self, thread: &str, name: &str, args: Value) -> Value {
        run(self.state.clone(), thread, name, args).await
    }

    fn sent(&self, name: &str) -> Vec<Value> {
        let requests = self.requests.lock().unwrap();
        let named = requests
            .iter()
            .filter(|r| r["name"] == name || r["method"] == name);
        named.cloned().collect()
    }

    /// Waits for the next open card and answers it.
    async fn answer(&self, thread: &str, decision: &str) -> Value {
        let card = self.next_card(thread).await;
        let id = card["requestId"].as_str().unwrap();
        let runtime = &self.state.turn_runtime;
        let done = runtime
            .resolve_pending_approval(&self.state, thread, id, decision, None)
            .await;
        assert!(done);
        card
    }

    async fn next_card(&self, thread: &str) -> Value {
        for _ in 0..200 {
            let kinds = |kind: &str| self.activities(thread, kind);
            let closed: Vec<Value> = kinds("approval.resolved")
                .iter()
                .map(|p| p["requestId"].clone())
                .collect();
            let open = kinds("approval.requested")
                .into_iter()
                .find(|p| !closed.contains(&p["requestId"]));
            if let Some(open) = open {
                return open;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no approval was asked for");
    }

    fn activities(&self, thread: &str, kind: &str) -> Vec<Value> {
        let db = self.state.db.as_ref().unwrap().lock().unwrap();
        let rows = db.list_thread_activities_json(thread).unwrap();
        let rows = rows.into_iter().filter(|row| row["kind"] == kind);
        rows.map(|row| row["payload"].clone()).collect()
    }

    fn audit(&self) -> Vec<Value> {
        let path = self.state.config.state_dir.join("computer-audit.jsonl");
        let text = std::fs::read_to_string(path).unwrap_or_default();
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

async fn run(state: Arc<AppState>, thread: &str, name: &str, args: Value) -> Value {
    let caller = GatewayCaller {
        thread_id: thread.into(),
        turn_id: Some(turn(thread)),
        workspace_write: thread == FULL,
        background_turn: None,
    };
    let result = crate::agent_gateway::call(&state, Some(&caller), name, args).await;
    result.expect("a gateway tool")
}

fn text(result: &Value) -> String {
    result["content"][0]["text"].as_str().unwrap().to_string()
}

fn body(result: &Value) -> Value {
    serde_json::from_str(&text(result)).unwrap()
}

fn done(structured: Value) -> Value {
    json!({ "ok": true, "result": { "structuredContent": structured, "content": [] } })
}

fn picture() -> Value {
    picture_of(400, 300)
}

fn picture_of(width: u32, height: u32) -> Value {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend_from_slice(&width.to_be_bytes());
    png.extend_from_slice(&height.to_be_bytes());
    let data = base64::engine::general_purpose::STANDARD.encode(png);
    json!({ "type": "image", "data": data, "mimeType": "image/png" })
}

fn one_window() -> Value {
    json!({ "windows": [
        { "pid": 7, "window_id": 1, "z_index": 1, "title": "Below", "app_name": "Files", "is_on_screen": true,
          "bounds": { "x": 0, "y": 0, "width": 100, "height": 100 } },
        { "pid": 9, "window_id": 3, "z_index": 5, "title": "Notes", "app_name": "Editor", "is_on_screen": true,
          "keyboard_focused": true, "bounds": { "x": 10, "y": 20, "width": 800, "height": 600 } },
    ] })
}

fn listed(state: &AppState, thread: &str) -> usize {
    let caller = GatewayCaller {
        thread_id: thread.into(),
        turn_id: Some(turn(thread)),
        workspace_write: false,
        background_turn: None,
    };
    let tools = crate::agent_gateway::definitions(state, Some(&caller));
    let names = tools.iter().filter_map(|tool| tool["name"].as_str());
    names.filter(|name| is_computer_tool(name)).count()
}

#[tokio::test]
async fn only_the_turn_that_asked_has_the_tools_and_its_end_reaches_the_app() {
    let host = host(|request| match request["name"].as_str() {
        Some("get_screen_size") => done(json!({ "width": 1920, "height": 1080 })),
        _ => json!({ "ok": true, "result": Value::Null }),
    })
    .await;
    let state = &host.state;
    assert_eq!(listed(state, FULL), SERVED);
    let size = body(&host.call(FULL, "computer_get_screen_size", json!({})).await);
    assert_eq!(size["screenSize"]["width"], 1920.0);
    let sent = &host.sent("get_screen_size")[0];
    assert_eq!(sent["task"]["turnId"], turn(FULL));
    assert_eq!(sent["capability"], "c".repeat(32));

    state.computer.end_turn(FULL, "another turn");
    assert_eq!(listed(state, FULL), SERVED);
    state.computer.end_turn(FULL, &turn(FULL));
    // This turn never called the app, so there is nothing to end there.
    state.computer.end_turn(ASKING, &turn(ASKING));
    assert_eq!(listed(state, FULL), 0);
    for _ in 0..2 {
        let refused = host.call(FULL, "computer_get_screen_size", json!({})).await;
        assert_eq!(body(&refused)["error"]["code"], "capability_denied");
    }
    assert_eq!(host.activities(FULL, "computer.control-denied").len(), 1);
    for _ in 0..100 {
        if !host.sent("end_task").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let ended = host.sent("end_task");
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0]["task"]["turnId"], turn(FULL));
}

#[tokio::test]
async fn windows_are_read_by_their_exact_identity() {
    let host = host(|request| {
        let args = &request["args"];
        match request["name"].as_str().unwrap_or_default() {
            "list_windows" => done(one_window()),
            "get_window_state" if args["window_id"] == 3 => {
                let mut reply = done(json!({
                    "pid": 9, "window_id": 3, "elements_complete": false, "screenshot_scale": 0.5,
                    "elements": [
                        { "role": "push button", "label": "Save", "enabled": true },
                        { "role": "entry", "label": "Title", "value": "Hello" },
                        { "role": "panel", "label": "" },
                    ],
                }));
                reply["result"]["content"] = json!([picture()]);
                reply
            }
            "get_window_state" => done(json!({ "pid": 9, "window_id": 3 })),
            "list_apps" => done(json!({ "apps": [
                { "pid": 1, "name": "systemd", "running": true },
                { "pid": 9, "name": "Editor", "running": true, "active": true },
                { "pid": 12, "name": "Tray", "running": true, "bundle_id": "org.tray" },
                { "pid": 0, "name": "Not started", "running": false, "bundle_id": "org.off" },
            ] })),
            "zoom" => {
                let mut reply = done(json!({ "width": 50, "height": 25 }));
                reply["result"]["content"] =
                    json!([{ "type": "image", "data": "abcd", "mimeType": "image/jpeg" }]);
                reply
            }
            _ => json!({ "ok": false, "error": "unexpected", "effect": "not-dispatched" }),
        }
    })
    .await;
    let windows = body(&host.call(FULL, "computer_list_windows", json!({})).await);
    assert_eq!(windows["windows"][0]["id"], "cua:9:3");
    assert_eq!(windows["windows"][1]["stackingIndex"], 1);
    let args = json!({ "app": "files" });
    let files = body(&host.call(FULL, "computer_list_windows", args).await);
    assert_eq!(files["windows"].as_array().unwrap().len(), 1);

    let apps = body(&host.call(FULL, "computer_list_apps", json!({})).await);
    let names: Vec<&Value> = apps["apps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| &a["name"])
        .collect();
    assert_eq!(names, ["Editor", "Tray"]);
    assert_eq!(apps["apps"][0]["windowCount"], 1);

    let args = json!({ "window_id": "cua:9:3", "label_contains": "SAV", "diff": true });
    let first = body(&host.call(FULL, "computer_get_state", args.clone()).await);
    assert_eq!(first["elementChanges"]["added"][0]["label"], "Save");
    let again = body(&host.call(FULL, "computer_get_state", args).await);
    assert_eq!(again["elementChanges"]["added"], json!([]));

    let shot = host.call(FULL, "computer_screenshot", json!({})).await;
    assert_eq!(body(&shot)["screenshot"]["width"], 400);
    assert!(body(&shot)["screenshot"].get("bytesBase64").is_none());
    assert_eq!(shot["content"][1]["type"], "image");

    let region = json!({ "window_id": "cua:9:3", "x": 100, "y": 50, "width": 100, "height": 50 });
    let zoomed = host.call(FULL, "computer_zoom", region).await;
    assert_eq!(zoomed["content"][1]["mimeType"], "image/jpeg");
    assert_eq!(host.sent("zoom")[0]["args"]["x2"], 100.0);
    let region = json!({ "window_id": "cua:9:3", "x": 750, "y": 0, "width": 100, "height": 50 });
    let outside = body(&host.call(FULL, "computer_zoom", region).await);
    assert_eq!(outside["error"], "invalid_geometry");

    // The app answered about another window than the one asked for.
    let args = json!({ "window_id": "cua:7:1" });
    let mixed_up = body(&host.call(FULL, "computer_get_state", args).await);
    assert_eq!(mixed_up["error"], "invalid_response");
    let args = json!({ "window_id": "cua:9:4" });
    let gone = body(&host.call(FULL, "computer_get_state", args).await);
    assert_eq!(gone["error"], "computer_window_not_found");

    let args = json!({ "window_id": "cua:9:3", "label": "save", "duration_ms": 1000 });
    let ready = host.call(FULL, "computer_wait", args).await;
    assert_eq!(body(&ready)["status"], "ready");
    assert_eq!(ready["content"][1]["type"], "image");
    let args = json!({ "window_id": "cua:9:3", "label": "Gone", "duration_ms": 200 });
    let late = body(&host.call(FULL, "computer_wait", args).await);
    assert_eq!(late["status"], "timeout");
    let args = json!({ "window_id": "cua:9:3", "settle": true, "duration_ms": 5000 });
    let quiet = body(&host.call(FULL, "computer_wait", args).await);
    assert_eq!(quiet["settled"], true);
    assert!(quiet["waitedMs"].as_u64().unwrap() < 5000);
    // Looking is not an action.
    assert!(host.audit().is_empty());
    assert!(host
        .activities(FULL, "computer.control-disclosure")
        .is_empty());
}

/// Full access does not cover the person's own pointer and keyboard.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_real_pointer_is_asked_for_once_a_turn_even_with_full_access() {
    let host = host(|request| match request["name"].as_str() {
        Some("list_windows") => done(one_window()),
        _ => done(json!({ "effect": "dispatched-unknown", "stop_key": "Ctrl+Alt+Esc" })),
    })
    .await;
    let click = json!({ "x": 5, "y": 6 });
    let first = {
        let (state, args) = (host.state.clone(), click.clone());
        tokio::spawn(async move { run(state, FULL, "computer_click", args).await })
    };
    let card = host.answer(FULL, "accept").await;
    assert_eq!(card["approvalScope"], "computer-foreground");
    assert_eq!(body(&first.await.unwrap())["stop_key"], "Ctrl+Alt+Esc");
    let sent = &host.sent("click")[0];
    assert_eq!(sent["deliveryMode"], "foreground");
    assert_eq!(sent["args"], json!({ "x": 5, "y": 6, "scope": "desktop" }));
    let words = json!({ "window_id": "cua:9:3", "text": "my words" });
    host.call(FULL, "computer_type_text", words).await;
    let typed = &host.sent("type_text")[0]["args"];
    assert_eq!((&typed["pid"], &typed["window_id"]), (&json!(9), &json!(3)));
    assert_eq!(host.activities(FULL, "approval.requested").len(), 1);
    assert!(!json!(host.audit()).to_string().contains("my words"));

    // A yes to routine actions is no yes to the pointer, and a no holds for the turn.
    let routine = {
        let state = host.state.clone();
        let args = json!({ "text": "x" });
        tokio::spawn(async move { run(state, ASKING, "computer_write_clipboard", args).await })
    };
    host.answer(ASKING, "accept").await;
    assert!(routine.await.unwrap()["isError"].is_null());
    let refused = {
        let (state, args) = (host.state.clone(), click.clone());
        tokio::spawn(async move { run(state, ASKING, "computer_click", args).await })
    };
    host.answer(ASKING, "decline").await;
    assert_eq!(refused.await.unwrap()["isError"], true);
    let again = host.call(ASKING, "computer_click", click).await;
    assert_eq!(again["isError"], true);
    assert_eq!(host.sent("click").len(), 1);
    assert_eq!(host.activities(ASKING, "approval.requested").len(), 2);
}

/// The preview and a zoom take pictures of other sizes than the one the agent saw.
#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn a_place_follows_the_picture_the_agent_saw() {
    let host = host(|request| match request["name"].as_str() {
        Some("list_windows") => done(one_window()),
        Some("get_window_state") => {
            let mut reply = done(json!({ "pid": 9, "window_id": 3 }));
            let small = request["args"]["max_dimension"] == 200;
            let (width, height) = if small { (200, 150) } else { (400, 300) };
            reply["result"]["content"] = json!([picture_of(width, height)]);
            reply
        }
        _ => done(json!({ "effect": "confirmed" })),
    })
    .await;
    let click = json!({ "window_id": "cua:9:3", "x": 100, "y": 30 });
    let unseen = body(&host.call(FULL, "computer_click", click.clone()).await);
    assert_eq!(unseen["error"], "window_not_seen");
    let look = json!({ "window_id": "cua:9:3", "max_dimension": 200 });
    host.call(FULL, "computer_screenshot", look).await;
    let clicked = body(&host.call(FULL, "computer_click", click).await);
    assert_eq!(clicked["effect"], "verified");
    let sent = &host.sent("click")[0];
    assert_eq!(
        (&sent["args"]["x"], &sent["args"]["y"]),
        (&json!(200.0), &json!(60.0))
    );
    assert_eq!(sent["deliveryMode"], "background");
}

#[tokio::test]
async fn an_app_is_opened_and_its_new_window_returned() {
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let host = host(move |request| match request["name"].as_str() {
        Some("launch_app") => {
            started.store(true, std::sync::atomic::Ordering::SeqCst);
            done(json!({ "effect": "dispatched-unknown", "app": "Editor" }))
        }
        _ => {
            let mut windows = one_window();
            if !started.load(std::sync::atomic::Ordering::SeqCst) {
                windows["windows"].as_array_mut().unwrap().pop();
            }
            done(windows)
        }
    })
    .await;
    let opened = json!({ "app": "editor" });
    let opened = body(&host.call(FULL, "computer_launch_app", opened).await);
    assert_eq!(opened["app"], "Editor");
    let windows = opened["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0]["id"], "cua:9:3");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_control_is_pressed_and_filled_by_its_ref() {
    let host = host(|request| {
        let args = &request["args"];
        match request["name"].as_str().unwrap_or_default() {
            "list_windows" => done(one_window()),
            "get_window_state" => done(json!({
                "pid": 9, "window_id": 3, "elements_complete": true,
                "elements": [
                    { "role": "push button", "label": "Send", "enabled": true, "ref": "a1" },
                    { "role": "text", "label": "", "enabled": true, "editable": true, "ref": "b2" },
                    { "role": "panel", "label": "" },
                ],
            })),
            "click" if args["ref"] == "a1" => {
                done(json!({ "effect": "dispatched-unknown", "message": "Accepted." }))
            }
            "click" => json!({ "ok": true, "result": {
                "isError": true,
                "content": [{ "type": "text", "text": "Read again." }],
                "structuredContent": { "effect": "refused", "code": "stale_ref", "message": "Read again." },
            } }),
            _ => done(json!({ "effect": "verified" })),
        }
    })
    .await;
    let window = "cua:9:3";
    let state = body(
        &host
            .call(FULL, "computer_get_state", json!({ "window_id": window }))
            .await,
    );
    let elements = state["elements"].as_array().unwrap();
    assert_eq!(elements.len(), 2, "a field without a name stays usable");
    assert_eq!(elements[0]["ref"], "a1");
    assert_eq!(elements[1]["editable"], true);

    let args = json!({ "window_id": window, "ref": "a1" });
    let pressed = body(&host.call(FULL, "computer_click", args.clone()).await);
    assert_eq!(pressed["effect"], "dispatched-unknown");
    assert_eq!(
        host.sent("click")[0]["args"],
        json!({ "pid": 9, "window_id": 3, "ref": "a1" })
    );
    let old = json!({ "window_id": window, "ref": "z9" });
    let refused = body(&host.call(FULL, "computer_click", old).await);
    assert_eq!(refused["error"], "stale_ref");
    assert_eq!(refused["effect"], "not-dispatched");
    let text_args = json!({ "window_id": window, "ref": "b2", "value": "my words" });
    let filled = body(&host.call(FULL, "computer_set_value", text_args).await);
    assert_eq!(filled["effect"], "verified");
    // The log says that something was typed, never what.
    let audit = host.audit();
    assert_eq!(audit.len(), 3);
    assert!(!json!(audit).to_string().contains("my words"));

    // Without full access the user is asked first, and a no sends nothing.
    let sent = host.sent("click").len();
    let running = {
        let state = host.state.clone();
        tokio::spawn(async move { run(state, ASKING, "computer_click", args).await })
    };
    host.answer(ASKING, "decline").await;
    assert_eq!(running.await.unwrap()["isError"], true);
    assert_eq!(host.sent("click").len(), sent);
}

#[tokio::test]
async fn one_answer_covers_the_turn_but_never_the_clipboard() {
    let host = host(
        |request| match request["name"].as_str().unwrap_or_default() {
            "clipboard_read" => done(json!({ "text": "a secret" })),
            _ => done(json!({ "effect": "verified" })),
        },
    )
    .await;
    let write = |text: &str| {
        let args = json!({ "text": text });
        let state = host.state.clone();
        tokio::spawn(async move { run(state, ASKING, "computer_write_clipboard", args).await })
    };
    let (one, two) = (write("first words"), write("second"));
    let card = host.answer(ASKING, "accept").await;
    assert_eq!(card["approvalScope"], "computer-task");
    assert_eq!(card["requestKind"], "tool");
    assert!(!card.to_string().contains("words"));
    assert_eq!(body(&one.await.unwrap())["written"], true);
    assert_eq!(body(&two.await.unwrap())["written"], true);
    assert_eq!(host.activities(ASKING, "approval.requested").len(), 1);
    assert_eq!(
        host.activities(ASKING, "computer.control-disclosure").len(),
        1
    );

    let state = host.state.clone();
    let read =
        tokio::spawn(async move { run(state, ASKING, "computer_read_clipboard", json!({})).await });
    let card = host.answer(ASKING, "decline").await;
    assert!(card.get("approvalScope").is_none());
    let read = read.await.unwrap();
    assert!(text(&read).contains("denied or cancelled; no input was sent"));
    assert!(host.sent("clipboard_read").is_empty());

    let audit = host.audit();
    assert_eq!(audit.len(), 3);
    assert_eq!(audit[2]["effect"], "refused");
    assert_eq!(audit[2]["code"], "approval_denied");
    assert!(!serde_json::to_string(&audit).unwrap().contains("words"));
    // Every card is closed for good.
    assert_eq!(host.activities(ASKING, "approval.resolved").len(), 2);
}

#[tokio::test]
async fn a_no_holds_for_the_turn_and_a_hung_up_call_closes_its_card() {
    let host = host(|_| done(json!({}))).await;
    let args = json!({ "text": "x" });
    let write = || {
        let (state, args) = (host.state.clone(), args.clone());
        tokio::spawn(async move { run(state, ASKING, "computer_write_clipboard", args).await })
    };
    let hung_up = write();
    host.next_card(ASKING).await;
    hung_up.abort();
    let _ = hung_up.await;
    for _ in 0..100 {
        if host.activities(ASKING, "approval.resolved").len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let asked = write();
    host.answer(ASKING, "decline").await;
    assert_eq!(asked.await.unwrap()["isError"], true);
    let again = host
        .call(ASKING, "computer_write_clipboard", args.clone())
        .await;
    assert!(text(&again).contains("denied"));
    assert_eq!(host.activities(ASKING, "approval.requested").len(), 2);
    assert!(host.sent("clipboard_write").is_empty());
}

#[tokio::test]
async fn an_action_that_may_have_happened_says_so() {
    let host = host(|request| match request["name"].as_str().unwrap_or_default() {
        "clipboard_write" => Value::Null,
        "clipboard_read" => json!({ "ok": true, "result": { "isError": true,
            "structuredContent": { "code": "desktop_input_paused", "effect": "refused", "wait_seconds": 3 },
            "content": [{ "type": "text", "text": "The user is typing." }] } }),
        _ => Value::Null,
    })
    .await;
    let args = json!({ "text": "x" });
    let lost = body(&host.call(FULL, "computer_write_clipboard", args).await);
    assert_eq!(lost["effect"], "dispatched-unknown");
    assert_eq!(lost["retryAllowed"], false);
    let paused = body(&host.call(FULL, "computer_read_clipboard", json!({})).await);
    assert_eq!(paused["effect"], "not-dispatched");
    assert_eq!(paused["error"], "computer_input_paused");
    assert_eq!(paused["wait_seconds"], 3.0);
    let read = body(&host.call(FULL, "computer_get_screen_size", json!({})).await);
    assert_eq!(read["effect"], "not-dispatched");

    let off = host
        .state
        .computer
        .set_enabled(&host.state, FULL, false)
        .unwrap();
    assert_eq!(off, json!({ "enabled": false, "generation": 1 }));
    assert_eq!(listed(&host.state, FULL), 0);
    assert_eq!(listed(&host.state, ASKING), SERVED);
}

#[tokio::test]
async fn the_browser_needs_a_bound_tab_and_keeps_files_in_the_workspace() {
    let host = host(|request| {
        let args = &request["args"];
        match request["name"].as_str().unwrap_or_default() {
            "get_cursor_position" => done(json!({ "available": false, "source": "synthetic" })),
            "browser_dialog" => done(json!({ "status": "refused", "refusal": {
                "code": "browser_input_trust_unavailable",
                "message": "retry with delivery_mode=\"foreground\"" } })),
            "browser_prepare" => done(json!({ "status": "ok", "prepared_pid": 55 })),
            "get_browser_state" => done(json!({ "status": "ok", "target_id": "bt-1", "tabs": [
                { "tab_id": "tab-1", "active": true, "url": "about:blank" },
                { "tab_id": "tab-2", "active": false } ] })),
            "browser_navigate" => done(json!({ "status": "ok", "target_id": args["target_id"],
                "tab_id": args["tab_id"], "url": args["url"],
                "verification": { "scope": "navigation", "method": "page_frame_tree", "status": "confirmed" } })),
            _ => done(json!({ "status": "ok" })),
        }
    })
    .await;
    let go = json!({ "target_id": "bt-1", "url": "https://example.com/" });
    let unbound = host
        .call(FULL, "computer_browser_navigate", go.clone())
        .await;
    assert_eq!(
        unbound["structuredContent"]["refusal"]["code"],
        "browser_tab_required"
    );
    let args = json!({ "allow_launch": true, "windowed": true });
    let shown = body(&host.call(FULL, "computer_browser_prepare", args).await);
    assert_eq!(shown["error"], "foreground_not_requested");
    let args = json!({ "allow_launch": true, "profile": { "mode": "isolated_new" } });
    let ready = host.call(FULL, "computer_browser_prepare", args).await;
    assert!(ready.to_string().contains("prepared_pid=55"));
    let bound = host
        .call(FULL, "computer_browser_state", json!({ "pid": 55 }))
        .await;
    assert!(bound.to_string().contains("tab_id=tab-1 (active)"));
    // A page's dialog cannot be answered here, so the reply names the way out.
    let dialog = json!({ "target_id": "bt-1", "tab_id": "tab-1", "action": "accept" });
    let stays = host.call(FULL, "computer_browser_dialog", dialog).await;
    assert!(
        text(&stays).contains("computer_browser_navigate"),
        "{stays}"
    );
    assert!(!stays.to_string().contains("delivery_mode"), "{stays}");
    let cursor = host
        .call(FULL, "computer_get_cursor_position", json!({}))
        .await;
    assert_eq!(body(&cursor)["error"], "cursor_position_unavailable");
    // Only the semantic snapshot can be searched.
    let search = json!({ "pid": 55, "query": "Send" });
    host.call(FULL, "computer_browser_state", search).await;
    let reads = host.sent("get_browser_state");
    assert_eq!(reads[0]["args"].get("snapshot_format"), None);
    assert_eq!(reads[1]["args"]["snapshot_format"], "semantic_v2");
    // Asking for an open profile again returns its browser and launches nothing.
    let named =
        json!({ "allow_launch": true, "profile": { "mode": "isolated_named", "name": "shop" } });
    for _ in 0..2 {
        let ready = host
            .call(FULL, "computer_browser_prepare", named.clone())
            .await;
        assert!(ready.to_string().contains("prepared_pid=55"));
    }
    let launches = host.sent("browser_prepare");
    assert_eq!(launches.len(), 3);
    assert_eq!(
        launches[2]["args"],
        json!({ "pid": 55, "allow_launch": false })
    );

    host.call(FULL, "computer_browser_navigate", go).await;
    assert_eq!(host.sent("browser_navigate")[0]["args"]["tab_id"], "tab-1");
    let key = json!({ "target_id": "bt-1", "tab_id": "tab-2", "ref": "e1" });
    host.call(FULL, "computer_browser_press", key).await;
    let pressed = &host.sent("browser_type")[0]["args"];
    assert_eq!(pressed["text"], "\n");
    let blind = json!({ "pid": 55, "url": "https://example.com/" });
    let blind = host.call(FULL, "computer_browser_navigate", blind).await;
    assert!(text(&blind).starts_with("refused (browser_target_required)"));

    let secret = tempfile::NamedTempFile::new().unwrap();
    std::os::unix::fs::symlink(secret.path(), host.root.join("link")).unwrap();
    std::fs::write(host.root.join("ok.txt"), "x").unwrap();
    let upload =
        |name: &str| json!({ "target_id": "bt-1", "ref": "e2", "files": [host.root.join(name)] });
    let refused = host
        .call(FULL, "computer_browser_upload", upload("link"))
        .await;
    assert!(text(&refused).contains("outside the active workspace"));
    assert!(host.sent("browser_set_input_files").is_empty());
    host.call(FULL, "computer_browser_upload", upload("ok.txt"))
        .await;
    assert_eq!(host.sent("browser_set_input_files").len(), 1);

    let effects: Vec<Value> = host.audit().iter().map(|e| e["effect"].clone()).collect();
    assert_eq!(
        effects,
        [
            "refused",
            "not-dispatched",
            "dispatched-unknown",
            "refused",
            "dispatched-unknown",
            "dispatched-unknown",
            "verified",
            "dispatched-unknown",
            "error",
            "dispatched-unknown"
        ]
    );
}

/// The driver's own summary of a refusal names no cause; its text does.
#[test]
fn a_refused_browser_action_says_why() {
    let result = json!({
        "content": [{ "type": "text", "text": "refused (browser_ref_stale): ref p2:1 is stale" }],
        "structuredContent": {
            "effect": "refused",
            "escalation": { "reason": "route_unavailable", "target": "page" },
        },
    });
    let shown = explain("computer_browser_click", &json!({ "ref": "p2:1" }), result);
    assert_eq!(
        shown["structuredContent"]["message"],
        "refused (browser_ref_stale): ref p2:1 is stale"
    );
}

#[test]
fn help_names_only_tools_that_are_served() {
    let served = |text: &str| {
        let words = text.split(|c: char| !(c.is_ascii_lowercase() || c == '_'));
        for word in words.filter(|word| word.starts_with("computer_")) {
            let family = word.ends_with('_');
            // Words the driver or the gateway answer with.
            let code = matches!(word, "computer_input_paused");
            assert!(family || code || is_computer_tool(word), "{word}");
        }
    };
    served(DEFINITIONS);
    served(super::super::computer_guidance::INSTRUCTIONS);
    let chapters = help(&json!({ "topic": "all" })).ok().unwrap();
    served(&text(&chapters));
    let topics = &RULES["computer_help"]["inputSchema"]["properties"]["topic"]["enum"];
    let topics: Vec<&str> = topics
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let mut chapters: Vec<&str> = CHAPTERS.iter().map(|(name, ..)| *name).collect();
    chapters.push("all");
    assert_eq!(topics, chapters);
    assert!(help(&json!({ "tool": "computer_move_window" })).is_err());
}

#[tokio::test]
async fn the_chat_watches_the_window_its_agent_works_in() {
    use futures_util::StreamExt as _;
    let host = host(|request| match request["name"].as_str() {
        Some("list_windows") => done(one_window()),
        Some("get_window_state") => {
            let mut reply = done(json!({ "pid": 9, "window_id": 3 }));
            reply["result"]["content"] = json!([picture()]);
            reply
        }
        _ => json!({ "ok": true, "result": Value::Null }),
    })
    .await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = crate::build_router((*host.state).clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let url = |id: &str| format!("ws://{address}/ws/computer-frames?computerId={id}");
    let unknown = tokio_tungstenite::connect_async(url("other")).await;
    assert!(unknown.unwrap_err().to_string().contains("404"));
    let (mut viewer, _) = tokio_tungstenite::connect_async(url("desktop"))
        .await
        .unwrap();

    let mut events = host.state.events.computer.subscribe();
    // Nothing was looked at yet, so there is nothing to show.
    let early = tokio::time::timeout(Duration::from_millis(1300), viewer.next()).await;
    assert!(early.is_err());
    host.call(FULL, "computer_screenshot", json!({})).await;
    let mut kinds = Vec::new();
    let mut state = Value::Null;
    while kinds.len() < 3 {
        let event = events.recv().await.unwrap();
        kinds.push(event["type"].as_str().unwrap().to_string());
        if event["type"] == "computer.thread-state" {
            state = event["state"].clone();
        }
    }
    assert_eq!(kinds[0], "computer.open-pane-requested");
    assert!(kinds.contains(&"computer.action".to_string()));
    assert_eq!(state["agentActive"], true);

    let frame = viewer.next().await.unwrap().unwrap().into_data();
    assert_eq!(frame[..4], [0x43, 0x53, 1, 1]);
    assert_eq!(&frame[17..24], b"desktop");
    assert_eq!(&frame[24..28], b"\x89PNG");
    let asked = host.sent("get_window_state");
    // The preview is not the model looking, so it unlocks no input.
    assert_ne!(asked.last().unwrap()["modelObservation"], true);
    assert_eq!(asked.last().unwrap()["preview"], true);
    // The same picture is not sent twice.
    let again = tokio::time::timeout(Duration::from_millis(1300), viewer.next()).await;
    assert!(again.is_err());

    host.state.computer.end_turn(FULL, &turn(FULL));
    let ended = events.recv().await.unwrap();
    assert_eq!(ended["state"]["agentActive"], false);
    assert!(ended["state"]["version"].as_u64() > state["version"].as_u64());
}

/// KDE and GNOME under Wayland: windows by accessibility, pictures of the whole screen only.
#[tokio::test]
async fn a_desktop_without_window_pictures_says_what_works_instead() {
    let listed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let lists = listed.clone();
    let host = host(move |request| match request["name"].as_str() {
        Some("list_windows") if lists.load(std::sync::atomic::Ordering::SeqCst) => {
            done(one_window())
        }
        Some("list_windows") => done(json!({ "windows": [] })),
        Some("get_window_state") => done(json!({
            "pid": 9, "window_id": 3,
            "screenshot_error": { "code": "surface_identity_unproven" },
        })),
        _ => json!({ "ok": false, "error": "unexpected", "effect": "not-dispatched" }),
    })
    .await;
    let args = json!({ "window_id": "cua:9:3" });
    let refused = host
        .call(FULL, "computer_screenshot", args)
        .await
        .to_string();
    assert!(refused.contains("window_capture_unsupported"), "{refused}");
    assert!(refused.contains("include_screenshot:true"), "{refused}");
    listed.store(false, std::sync::atomic::Ordering::SeqCst);
    let none = body(&host.call(FULL, "computer_list_windows", json!({})).await);
    assert_eq!(none["windows"], json!([]));
    assert!(none["note"].as_str().unwrap().contains("Wayland"));
}
