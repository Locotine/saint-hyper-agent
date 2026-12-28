//! Computer: what an agent may do with the desktop, and for how long (TypeScript
//! `ComputerManager`, `ComputerControlState` and `computerActivation.ts`).
//!
//! A turn gets the `computer_*` tools only when its message asked for them, with
//! `/computer-use` or the chat's own switch. The desktop app owns the driver; this module asks
//! the user, sends the calls to the app, writes them down, and ends the task with the turn.

mod approval;
mod audit;
mod control;
pub(crate) mod host;
pub(crate) mod live;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, MutexGuard};

use serde_json::{json, Value};

pub(crate) use approval::Answer;
use approval::Scope;

pub(crate) use audit::Entry as AuditEntry;

use crate::agent_gateway::GatewayCaller;
use crate::rpc::orchestration::emit_activity;
use crate::rpc_ws::RpcError;
use crate::AppState;

const DISCLOSURE: &str = "Computer control ON for this turn: the agent is driving the desktop and the user can switch it off in Settings.";
const NO_HOST: &str =
    "Computer requires a connected Saint desktop host, which owns native access on that computer.";
const MAX_INTENTS: usize = 256;

/// What a message asked for, fixed when it was sent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Intent {
    mode: Mode,
    generation: u64,
    /// The user typed `/computer-use`, which also switches Computer back on.
    invoked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Off,
    /// This one message.
    Request,
    /// Every message of the chat.
    Chat,
}

/// The task after `/computer-use` at the start of a message (TypeScript
/// `parseComputerInvocation`). Four spaces or a tab make it code, not a command.
pub(crate) fn invocation(text: &str) -> Option<&str> {
    let line = text.trim_start_matches(' ');
    let command = "/computer-use";
    if text.len() - line.len() > 3 || !line.get(..command.len())?.eq_ignore_ascii_case(command) {
        return None;
    }
    let rest = &line[command.len()..];
    (rest.is_empty() || rest.starts_with([' ', '\t', '\r', '\n'])).then(|| rest.trim())
}

/// What the provider reads instead of a message that starts with `/computer-use`.
pub(crate) fn without_invocation<'a>(text: &'a str, origin: Option<&str>) -> &'a str {
    match invocation(text).filter(|_| by_user(origin)) {
        Some("") => "Use Saint Computer for this task.",
        Some(task) => task,
        None => text,
    }
}

fn by_user(origin: Option<&str>) -> bool {
    matches!(origin, None | Some("user"))
}

impl Intent {
    /// Reads a message's own fields and text (TypeScript `computerActivationMetadata`).
    pub fn of(command: &Value, text: &str, origin: Option<&str>) -> Self {
        let mode = command["computerControlMode"].as_str();
        let chat = match mode {
            Some(mode) => mode == "chat",
            None => command["enableComputerControl"] == true,
        };
        let invoked = by_user(origin) && invocation(text).is_some();
        // Saint itself writes this for the task of an external integration that may use Computer.
        let granted = origin == Some("agent") && mode == Some("request");
        Self {
            mode: if chat {
                Mode::Chat
            } else if invoked || granted {
                Mode::Request
            } else {
                Mode::Off
            },
            generation: command["computerControlGeneration"].as_u64().unwrap_or(0),
            invoked,
        }
    }

    /// Adds the fields `thread.turn-start-requested` carries.
    pub fn describe(self, event: &mut Value) {
        event["computerControlMode"] = json!(match self.mode {
            Mode::Off => "off",
            Mode::Request => "request",
            Mode::Chat => "chat",
        });
        event["enableComputerControl"] = json!(self.mode != Mode::Off);
        event["computerControlGeneration"] = json!(self.generation);
    }
}

/// Why a call to the desktop did not do what was asked (TypeScript `CuaActionError`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ActionError {
    pub code: String,
    /// `not-dispatched` or `dispatched-unknown`.
    pub effect: &'static str,
    pub message: String,
    pub wait_seconds: Option<f64>,
}

impl ActionError {
    pub fn not_sent(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            effect: "not-dispatched",
            message: message.into(),
            wait_seconds: None,
        }
    }

    pub fn payload(&self) -> Value {
        let mut payload = json!({
            "error": self.code,
            "effect": self.effect,
            "message": self.message,
            "retryAllowed": false,
        });
        if let Some(seconds) = self.wait_seconds {
            payload["wait_seconds"] = json!(seconds);
        }
        payload
    }
}

struct Running {
    turn_id: String,
    /// The desktop app knows this turn, so it must be told when the turn ends.
    reached_host: bool,
    disclosed: bool,
    /// The chat knows that this turn drives.
    shown: bool,
    /// The host call that takes a picture of what the turn last worked in.
    view: Option<Value>,
}

#[derive(Default)]
pub(crate) struct Computer {
    control: Mutex<Option<control::ControlFile>>,
    /// Intents of turns that have not started, oldest first. Without one a turn has no tools.
    intents: Mutex<VecDeque<(String, Intent)>>,
    /// The turns that have the tools now, by thread.
    running: Mutex<HashMap<String, Running>>,
    /// Threads whose browsers are still open in the desktop app.
    browsers: Mutex<HashSet<String>>,
    denials: Mutex<VecDeque<String>>,
    /// The app's count of locks, sleeps and take-overs.
    interruptions: Mutex<Option<u64>>,
    approvals: approval::Approvals,
    audit: audit::AuditLog,
    /// The thread whose window or tab the preview shows.
    watched: Mutex<Option<String>>,
    /// The last state sent for each driving thread, and where it was sent.
    shown: Mutex<HashMap<String, (tokio::sync::broadcast::Sender<Value>, Value)>>,
    version: std::sync::atomic::AtomicU64,
    /// Tabs of the browsers each thread bound, and what it last read of a window.
    pub(crate) seen: Mutex<crate::agent_gateway::ComputerMemory>,
    #[cfg(test)]
    pub(crate) test_host: Mutex<Option<host::Endpoint>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Computer {
    fn endpoint(&self) -> Option<host::Endpoint> {
        #[cfg(test)]
        if let Some(endpoint) = locked(&self.test_host).clone() {
            return Some(endpoint);
        }
        host::Endpoint::from_env()
    }

    fn control<T>(&self, state: &AppState, act: impl FnOnce(&mut control::ControlFile) -> T) -> T {
        let mut control = locked(&self.control);
        let open = || control::ControlFile::open(&state.config.state_dir);
        act(control.get_or_insert_with(open))
    }

    /// Keeps what a message asked for until its turn starts.
    pub fn remember(&self, turn_id: &str, intent: Intent) {
        let mut intents = locked(&self.intents);
        if intents.len() >= MAX_INTENTS {
            intents.pop_front();
        }
        intents.push_back((turn_id.to_string(), intent));
    }

    /// What the message of a turn that has not started asked for.
    pub fn intent(&self, turn_id: &str) -> Option<Intent> {
        let intents = locked(&self.intents);
        let found = intents.iter().find(|(id, _)| id == turn_id);
        found.map(|(_, intent)| *intent)
    }

    /// Whether the turn that starts now gets the tools (TypeScript `admitControl`).
    pub fn begin_turn(&self, state: &AppState, thread_id: &str, turn_id: &str) -> bool {
        let intent = {
            let mut intents = locked(&self.intents);
            let at = intents.iter().position(|(id, _)| id == turn_id);
            at.and_then(|at| intents.remove(at))
                .map(|(_, intent)| intent)
        };
        let admitted = self.control(state, |control| match intent {
            // Saint started this turn itself: it goes on as the chat was left.
            None => Ok(control.continues_chat(thread_id)),
            Some(intent) => {
                let now = control.get(thread_id);
                if intent.invoked && now.disabled && now.generation == intent.generation {
                    control.set_enabled(thread_id, true)?;
                }
                let on = intent.mode != Mode::Off && control.allows(thread_id, intent.generation);
                control.record_chat(thread_id, on && intent.mode == Mode::Chat)?;
                Ok::<_, String>(on)
            }
        });
        let admitted = admitted.unwrap_or_else(|error| {
            tracing::warn!(%error, "Computer stays off for this turn");
            false
        });
        // The turn before may still be saving its results.
        let before = locked(&self.running)
            .get(thread_id)
            .map(|turn| turn.turn_id.clone());
        if let Some(before) = before {
            self.end_turn(thread_id, &before);
        }
        if admitted {
            let turn = Running {
                turn_id: turn_id.to_string(),
                reached_host: false,
                disclosed: false,
                shown: false,
                view: None,
            };
            locked(&self.running).insert(thread_id.to_string(), turn);
        }
        admitted
    }

    /// Whether this exact turn has the tools.
    pub fn is_on(&self, thread_id: &str, turn_id: Option<&str>) -> bool {
        let running = locked(&self.running);
        running
            .get(thread_id)
            .is_some_and(|turn| Some(turn.turn_id.as_str()) == turn_id)
    }

    /// Whether the thread's running turn has used the desktop.
    pub fn is_driving(&self, thread_id: &str) -> bool {
        let running = locked(&self.running);
        running.get(thread_id).is_some_and(|turn| turn.reached_host)
    }

    /// Takes the tools away, and says whether the desktop app has to be told.
    fn take_away(&self, thread_id: &str, turn_id: Option<&str>) -> Option<Running> {
        let mut running = locked(&self.running);
        let turn = running.get(thread_id)?;
        if turn_id.is_some_and(|id| id != turn.turn_id) {
            return None;
        }
        self.approvals.forget(thread_id);
        let turn = running.remove(thread_id);
        self.hide(thread_id);
        turn
    }

    /// Ends the turn's task: its cursor and preview go, its browsers stay for the next turn.
    pub fn end_turn(&self, thread_id: &str, turn_id: &str) {
        let Some(turn) = self.take_away(thread_id, Some(turn_id)) else {
            return;
        };
        if turn.reached_host {
            let task = json!({ "threadId": thread_id, "turnId": turn_id });
            self.tell("end_task", task);
        }
    }

    /// The user pressed Stop: what is being done stops now, and later turns do not turn
    /// Computer back on by themselves.
    pub fn stop(&self, state: &AppState, thread_id: &str) {
        let cleared = self.control(state, |control| control.record_chat(thread_id, false));
        if let Err(error) = cleared {
            tracing::warn!(%error, "The chat's Computer switch could not be cleared");
        }
        self.halt(thread_id);
    }

    fn halt(&self, thread_id: &str) {
        let Some(turn) = self.take_away(thread_id, None) else {
            return;
        };
        if turn.reached_host {
            let task = json!({ "threadId": thread_id, "turnId": turn.turn_id });
            self.tell("stop", task);
        }
    }

    /// `computer.setControlEnabled`.
    pub fn set_enabled(
        &self,
        state: &AppState,
        thread_id: &str,
        enabled: bool,
    ) -> Result<Value, RpcError> {
        let saved = self.control(state, |control| {
            control.set_enabled(thread_id, enabled)?;
            Ok::<_, String>(control.get(thread_id))
        });
        if !enabled {
            // Whatever happened to the file, this chat's agent stops now.
            self.halt(thread_id);
        }
        let control = saved.map_err(RpcError::new)?;
        Ok(json!({ "enabled": !control.disabled, "generation": control.generation }))
    }

    /// The thread is gone, and so are its browsers.
    pub fn forget_thread(&self, state: &AppState, thread_id: &str) {
        self.halt(thread_id);
        locked(&self.seen).forget(thread_id);
        let forgotten = self.control(state, |control| control.forget(thread_id));
        if let Err(error) = forgotten {
            tracing::warn!(%error, "A deleted chat's Computer switch could not be removed");
        }
        let had_browser = locked(&self.browsers).remove(thread_id);
        if had_browser {
            let task = json!({ "threadId": thread_id });
            self.tell("end_browser_thread", task);
        }
    }

    /// Does not wait for the desktop app: Stop must not hang on it.
    fn tell(&self, method: &'static str, task: Value) {
        let (Some(endpoint), Ok(runtime)) =
            (self.endpoint(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        runtime.spawn(async move {
            let request = json!({ "method": method, "task": task });
            let problem = match endpoint.exchange(request).await {
                Ok(reply) if reply["ok"] == true => return,
                Ok(reply) => reply["error"].as_str().unwrap_or("refused").to_string(),
                Err(unanswered) => unanswered.message.to_string(),
            };
            tracing::warn!(method, %problem, "Computer task was not ended by the desktop app");
        });
    }

    /// Asks the user, unless the session has full access or this turn was already answered.
    /// Reading the clipboard is asked about every time, and `real_input`, which takes the
    /// person's own pointer or keyboard, once in every turn even with full access.
    pub async fn authorize(
        &self,
        state: &AppState,
        caller: &GatewayCaller,
        tool: &str,
        args: &Value,
        real_input: bool,
    ) -> Result<Answer, ActionError> {
        let Some(turn_id) = caller.turn_id.as_deref() else {
            return Ok(Answer::Cancelled);
        };
        let thread_id = &caller.thread_id;
        let approvals = &self.approvals;
        let answer = if real_input {
            approvals
                .for_turn(state, caller, turn_id, tool, args, Scope::RealInput)
                .await?
        } else if caller.workspace_write {
            Answer::Accepted
        } else if tool == "computer_read_clipboard" {
            approvals
                .ask(state, thread_id, turn_id, tool, args, None)
                .await?
        } else {
            approvals
                .for_turn(state, caller, turn_id, tool, args, Scope::Task)
                .await?
        };
        if answer == Answer::Accepted && self.first_action(thread_id, turn_id) {
            emit_activity(
                state,
                thread_id,
                turn_id,
                "info",
                "computer.control-disclosure",
                DISCLOSURE,
                json!({ "disclosure": DISCLOSURE }),
            );
        }
        Ok(answer)
    }

    fn first_action(&self, thread_id: &str, turn_id: &str) -> bool {
        let mut running = locked(&self.running);
        let turn = running.get_mut(thread_id);
        turn.filter(|turn| turn.turn_id == turn_id)
            .is_some_and(|turn| !std::mem::replace(&mut turn.disclosed, true))
    }

    /// Shows once per turn and tool that the agent wanted Computer while it is off.
    pub fn show_denial(&self, state: &AppState, caller: &GatewayCaller, tool: &str) {
        let Some(turn_id) = caller.turn_id.as_deref() else {
            return;
        };
        let key = format!("{}:{turn_id}:{tool}", caller.thread_id);
        {
            let mut denials = locked(&self.denials);
            if denials.contains(&key) {
                return;
            }
            if denials.len() >= MAX_INTENTS {
                denials.pop_front();
            }
            denials.push_back(key);
        }
        emit_activity(
            state,
            &caller.thread_id,
            turn_id,
            "error",
            "computer.control-denied",
            "Computer control is off for this chat",
            json!({ "toolName": tool }),
        );
    }

    pub fn record(&self, state: &AppState, entry: AuditEntry<'_>) {
        self.audit.record(&state.config.state_dir, entry);
    }

    /// Runs one driver tool in the desktop app and returns its result as the driver gave it.
    pub async fn run(
        &self,
        caller: &GatewayCaller,
        name: &str,
        args: Value,
        mutation: bool,
        observes: bool,
    ) -> Result<Value, ActionError> {
        let Some(endpoint) = self.endpoint() else {
            return Err(ActionError::not_sent("computer_host_unavailable", NO_HOST));
        };
        let browser = name.contains("browser");
        {
            let mut running = locked(&self.running);
            let turn = running.get_mut(&caller.thread_id);
            let turn = turn.filter(|turn| Some(&turn.turn_id) == caller.turn_id.as_ref());
            let Some(turn) = turn else {
                return Err(ActionError::not_sent(
                    "computer_control_revoked",
                    "Computer control was switched off for this chat. No input was sent.",
                ));
            };
            turn.reached_host = true;
            if browser {
                locked(&self.browsers).insert(caller.thread_id.clone());
            }
        }
        let request = json!({
            "method": "call",
            "name": name,
            "args": &args,
            "task": { "threadId": caller.thread_id, "turnId": caller.turn_id },
                        // Only the person's own pointer and keyboard work on the desktop as a whole.
            "deliveryMode": if args["scope"] == "desktop" { "foreground" } else { "background" },

            "modelObservation": observes,
        });
        let unknown = |sent: bool| {
            if sent && mutation {
                "dispatched-unknown"
            } else {
                "not-dispatched"
            }
        };
        let mut reply = endpoint
            .exchange(request)
            .await
            .map_err(|unanswered| ActionError {
                code: "computer_host_unavailable".to_string(),
                effect: unknown(unanswered.sent),
                message: unanswered.message.to_string(),
                wait_seconds: None,
            })?;
        self.note_interruptions(&reply);
        if reply["ok"] != true {
            return Err(ActionError {
                code: "cua_action_failed".to_string(),
                effect: unknown(reply["effect"] == "dispatched-unknown"),
                message: reply["error"]
                    .as_str()
                    .unwrap_or("Cua host failed.")
                    .to_string(),
                wait_seconds: None,
            });
        }
        let result = reply["result"].take();
        if result["isError"] != true {
            self.note_view(caller, name, &args, &result);
        }
        Ok(result)
    }

    /// A lock, a sleep or the user taking over ends every consent given before it.
    fn note_interruptions(&self, reply: &Value) {
        let Some(count) = reply["desktopInterruptions"].as_u64() else {
            return;
        };
        let before = locked(&self.interruptions).replace(count);
        if before.is_some_and(|before| before != count) {
            self.approvals.forget_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_command_at_the_start_of_the_users_message_asks_for_computer() {
        assert_eq!(invocation("/computer-use open a page"), Some("open a page"));
        assert_eq!(invocation("  /Computer-Use\nopen"), Some("open"));
        assert_eq!(invocation("/computer-use"), Some(""));
        for text in [
            "    /computer-use x",
            "please /computer-use x",
            "/computer-used",
            "/computer-ü",
            "",
        ] {
            assert_eq!(invocation(text), None, "{text}");
        }
        assert_eq!(
            without_invocation("/computer-use", Some("user")),
            "Use Saint Computer for this task."
        );
        // An agent cannot hand itself the desktop by writing the command.
        assert_eq!(
            without_invocation("/computer-use x", Some("agent")),
            "/computer-use x"
        );
        assert_eq!(
            Intent::of(&json!({}), "/computer-use x", Some("agent")).mode,
            Mode::Off
        );
    }

    #[test]
    fn a_turn_gets_the_tools_it_was_sent_with() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = AppState::new(None);
        std::sync::Arc::make_mut(&mut state.config).state_dir = dir.path().to_path_buf();
        let computer = Computer::default();
        let start = |turn: &str, command: Value, text: &str| {
            computer.remember(turn, Intent::of(&command, text, Some("user")));
            computer.begin_turn(&state, "t", turn)
        };
        assert!(!start("u1", json!({}), "hello"));
        let request = json!({ "computerControlMode": "request" });
        assert!(!start("u1", request.clone(), "hello"));
        computer.remember("a1", Intent::of(&request, "hello", Some("agent")));
        assert!(computer.begin_turn(&state, "t", "a1"));
        assert!(!computer.begin_turn(&state, "t", "a2"));
        assert!(start("u2", json!({}), "/computer-use look"));
        assert!(computer.is_on("t", Some("u2")) && !computer.is_on("t", Some("u1")));
        // The command was for one message only.
        assert!(!computer.begin_turn(&state, "t", "goal"));
        assert!(!computer.is_on("t", Some("u2")));

        assert!(start("u3", json!({ "enableComputerControl": true }), "hi"));
        assert!(computer.begin_turn(&state, "t", "goal-2"));

        let set = |on| {
            computer
                .control(&state, |c| c.set_enabled("t", on))
                .unwrap()
        };
        set(false);
        // Queued before the switch: it must not turn Computer on again.
        set(true);
        assert!(!start("u4", json!({ "computerControlMode": "chat" }), "hi"));
        let current = json!({ "computerControlMode": "chat", "computerControlGeneration": 1 });
        assert!(start("u5", current.clone(), "hi"));
        set(false);
        assert!(!start("u6", current, "hi"));
        let asked = json!({ "computerControlGeneration": 2 });
        assert!(start("u7", asked, "/computer-use again"));
    }
}
