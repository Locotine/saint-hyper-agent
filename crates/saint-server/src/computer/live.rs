//! What the chat shows while an agent uses Computer (TypeScript `computerFrameRoute.ts`,
//! `stillFramePublisher.ts` and the events of `ComputerManager`): that the turn drives, what it
//! just did, and pictures of the window or tab it works in, never of the whole desktop.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use serde_json::{json, Value};

use super::{locked, Computer};
use crate::agent_gateway::GatewayCaller;
use crate::{auth, AppState};

const COMPUTER_ID: &str = "desktop";
const STILL_INTERVAL: Duration = Duration::from_secs(1);
const STILL_SIDE: u64 = 1536;
/// `packages/shared/src/computerFrame.ts`.
const FRAME_MAGIC: u16 = 0x5343;
const FRAME_VERSION: u8 = 1;
const FLAG_KEYFRAME: u8 = 1;
const RESYNC: &str = "computer.frame.resync";

impl Computer {
    /// Remembers the window or tab a finished call worked in.
    pub(super) fn note_view(
        &self,
        caller: &GatewayCaller,
        name: &str,
        args: &Value,
        reply: &Value,
    ) {
        let data = &reply["structuredContent"];
        let given = |key: &str| [&args[key], &data[key]].into_iter().find(|v| !v.is_null());
        let target = given("target_id").filter(|id| id.as_str().is_some_and(|id| !id.is_empty()));
        let view = if let Some(target) = target {
            let mut wanted = json!({ "target_id": target, "include_screenshot": true });
            let tab = given("tab_id").or_else(|| {
                let tabs = data["tabs"].as_array()?;
                crate::agent_gateway::obvious_tab(tabs)
            });
            if let Some(tab) = tab {
                wanted["tab_id"] = tab.clone();
            }
            json!({ "name": "get_browser_state", "args": wanted })
        } else if name == "get_window_state" {
            json!({ "name": name, "args": {
                "pid": args["pid"],
                "window_id": args["window_id"],
                "include_screenshot": true,
                "include_accessibility_tree": false,
                "max_dimension": STILL_SIDE,
            } })
        } else {
            return;
        };
        let mut running = locked(&self.running);
        let turn = running.get_mut(&caller.thread_id);
        let turn = turn.filter(|turn| Some(&turn.turn_id) == caller.turn_id.as_ref());
        if let Some(turn) = turn {
            // A reply that names no tab keeps the one known for the same browser.
            let mut view = view;
            if let Some(before) = &turn.view {
                let same = before["args"]["target_id"] == view["args"]["target_id"];
                if same && view["args"]["tab_id"].is_null() && before["args"]["tab_id"].is_string()
                {
                    view["args"]["tab_id"] = before["args"]["tab_id"].clone();
                }
            }
            turn.view = Some(view);
            *locked(&self.watched) = Some(caller.thread_id.clone());
        }
    }

    /// A picture of what the agent worked in last. `None` when there is nothing to show.
    // ponytail: one picture for all chats, as the protocol names a computer and not a chat. Two
    // chats that drive at once both show the latest window; a chat id in the URL would split them.
    async fn still(&self) -> Option<Vec<u8>> {
        let thread_id = locked(&self.watched).clone()?;
        let request = {
            let running = locked(&self.running);
            let turn = running.get(&thread_id)?;
            let mut request = turn.view.clone()?;
            request["method"] = json!("call");
            // Read apart from the agent: each read of a page replaces the refs of its session.
            request["preview"] = json!(true);
            request["task"] = json!({ "threadId": thread_id, "turnId": turn.turn_id });
            request
        };
        let reply = self.endpoint()?.exchange(request).await.ok()?;
        if reply["ok"] != true || reply["result"]["isError"] == true {
            return None;
        }
        let parts = reply["result"]["content"].as_array()?;
        let image = parts.iter().find(|part| part["type"] == "image")?;
        let data = image["data"].as_str()?;
        base64::engine::general_purpose::STANDARD.decode(data).ok()
    }

    /// Tells the chat about a tool call that worked. The first one of a turn opens the preview.
    pub fn show_action(&self, state: &AppState, caller: &GatewayCaller, tool: &str) {
        let first = {
            let mut running = locked(&self.running);
            let turn = running.get_mut(&caller.thread_id);
            let turn = turn.filter(|turn| Some(&turn.turn_id) == caller.turn_id.as_ref());
            // A tool that asked nothing of the desktop shows nothing.
            let Some(turn) = turn.filter(|turn| turn.reached_host) else {
                return;
            };
            !std::mem::replace(&mut turn.shown, true)
        };
        let events = &state.events.computer;
        let thread_id = &caller.thread_id;
        if first {
            let _ = events.send(json!({
                "type": "computer.open-pane-requested", "threadId": thread_id,
            }));
            self.show_state(state, caller);
        }
        let _ = events.send(json!({
            "type": "computer.action", "action": tool, "ok": true, "threadId": thread_id,
        }));
    }

    /// Sends the chat's state once the desktop app has described itself.
    fn show_state(&self, state: &AppState, caller: &GatewayCaller) {
        let (state, caller) = (state.clone(), caller.clone());
        tokio::spawn(async move {
            let mut now =
                crate::rpc::server_and_provider::computer_thread_state(&state, &caller.thread_id)
                    .await;
            // Every signed-in device gets these events, and only the owner may read titles.
            for window in now["windows"].as_array_mut().into_iter().flatten() {
                window["title"] = json!("");
            }
            let computer = &state.computer;
            let running = locked(&computer.running);
            let turn = running.get(&caller.thread_id);
            if !turn.is_some_and(|turn| Some(&turn.turn_id) == caller.turn_id.as_ref()) {
                return;
            }
            now["version"] = json!(computer.next_version());
            let mut shown = locked(&computer.shown);
            shown.insert(
                caller.thread_id.clone(),
                (state.events.computer.clone(), now.clone()),
            );
            let _ = state.events.computer.send(thread_state(now));
        });
    }

    /// The turn no longer drives: the preview closes.
    pub(super) fn hide(&self, thread_id: &str) {
        let Some((events, mut last)) = locked(&self.shown).remove(thread_id) else {
            return;
        };
        last["agentActive"] = json!(false);
        last["version"] = json!(self.next_version());
        let _ = events.send(thread_state(last));
    }

    /// Clients keep the state with the highest version.
    pub fn next_version(&self) -> u64 {
        use std::sync::atomic::Ordering::Relaxed;
        self.version.fetch_add(1, Relaxed) + 1
    }
}

fn thread_state(state: Value) -> Value {
    json!({ "type": "computer.thread-state", "state": state })
}

fn frame(sequence: u32, picture: &[u8]) -> Vec<u8> {
    let now = chrono::Utc::now().timestamp_millis() as f64;
    let mut out = Vec::with_capacity(17 + COMPUTER_ID.len() + picture.len());
    out.extend_from_slice(&FRAME_MAGIC.to_le_bytes());
    out.extend_from_slice(&[FRAME_VERSION, FLAG_KEYFRAME]);
    out.extend_from_slice(&sequence.to_le_bytes());
    out.extend_from_slice(&now.to_le_bytes());
    out.push(COMPUTER_ID.len() as u8);
    out.extend_from_slice(COMPUTER_ID.as_bytes());
    out.extend_from_slice(picture);
    out
}

/// `/ws/computer-frames`. Pictures of the owner's screen are for the owner only.
pub(crate) fn upgrade(
    ws: WebSocketUpgrade,
    uri: &Uri,
    headers: &HeaderMap,
    state: Arc<AppState>,
) -> Response {
    let refuse = |status: StatusCode, message: &str| {
        (status, axum::Json(json!({ "error": message }))).into_response()
    };
    let session = match auth::authenticate_ws_upgrade(&state, headers, uri.query()) {
        Ok(session) => session,
        Err((status, message)) => return refuse(status, message),
    };
    let owner = match &session {
        Some(session) => session.role == "owner",
        None => !state.config.requires_auth(),
    };
    if !owner {
        let message = "Owner authorization is required for this operation.";
        return refuse(StatusCode::FORBIDDEN, message);
    }
    let query = Query::<HashMap<String, String>>::try_from_uri(uri).unwrap_or_default();
    match query.get("computerId").map(|id| id.trim()) {
        None | Some("") => return refuse(StatusCode::BAD_REQUEST, "Missing computerId"),
        Some(COMPUTER_ID) => {}
        Some(_) => return refuse(StatusCode::NOT_FOUND, "Unknown computer"),
    }
    if state.computer.endpoint().is_none() {
        let message = "Computer streaming is unavailable";
        return refuse(StatusCode::NOT_FOUND, message);
    }
    let registered = match &session {
        None => None,
        Some(session) => match state.auth.register_ws_session(&session.session_id) {
            Some((id, revoked)) => Some((session.session_id.clone(), id, revoked)),
            None => {
                let message = "Too many concurrent WebSocket connections for this session.";
                return refuse(StatusCode::TOO_MANY_REQUESTS, message);
            }
        },
    };
    ws.max_message_size(1024)
        .on_upgrade(move |socket| async move {
            let Some((session_id, id, revoked)) = registered else {
                return stream(socket, &state).await;
            };
            tokio::select! {
                _ = stream(socket, &state) => {}
                _ = revoked => {}
            }
            state.auth.unregister_ws_session(&session_id, id);
        })
}

/// Sends a picture whenever it differs from the last one, until the viewer leaves.
async fn stream(mut socket: WebSocket, state: &AppState) {
    let mut ticks = tokio::time::interval(STILL_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last: Option<Vec<u8>> = None;
    let mut sequence = 0u32;
    loop {
        tokio::select! {
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) if text.as_str() == RESYNC => last = None,
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
            _ = ticks.tick() => {
                let Some(picture) = state.computer.still().await else {
                    continue;
                };
                if last.as_ref() == Some(&picture) {
                    continue;
                }
                sequence = sequence.wrapping_add(1);
                let sent = socket.send(Message::Binary(frame(sequence, &picture).into())).await;
                if sent.is_err() {
                    return;
                }
                last = Some(picture);
            }
        }
    }
}
