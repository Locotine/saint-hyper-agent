// FILE: cua_host/calls.rs
// Purpose: Dispatches one computer call to the driver: who asks, whether it may run now,
//          which driver session it runs in, and what an interrupted call reports.
// Layer: Desktop Computer-Use host.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

#[cfg(target_os = "linux")]
use super::admission::is_real_input;
use super::admission::{
    browser_call_is_read_only, browser_stop_problem, control_action_refusal, input_monitor_refusal,
    interrupted_refusal, is_action_tool, is_browser_mutation, is_browser_tool, is_control_action,
    is_input_tool, is_isolated_browser_setup, is_known_tool, is_read_tool, is_session_death,
    linux_refusal, paused_refusal, self_target_refusal, stop_key_refusal, Refusal,
};
use super::escape_monitor::MonitorState;
#[cfg(target_os = "linux")]
use super::linux_access::Problem;
use super::*;

/// How long mutating calls are refused after the person pressed Escape.
const ESCAPE_INPUT_COOLDOWN: Duration = Duration::from_millis(1_500);
const SESSION_TIMEOUT: Duration = Duration::from_secs(10);
/// The server gives a call 35 seconds to answer, which includes doing it.
const SERVER_WAITS: Duration = Duration::from_secs(30);
const CURSOR_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_TRACKED: usize = 256;
const MAX_LABEL_CHARS: usize = 120;

const STOPPED_BY_USER: &str = "The user stopped computer use for this turn. Do not retry actions.";
const CANCELLED: &str = "Cancelled before dispatch.";

/// The thread, and usually the turn, a request works for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Task {
    pub thread_id: String,
    pub turn_id: Option<String>,
    label: Option<String>,
}

impl Task {
    /// `Err` when a task is given but unusable, so that it is never dropped silently.
    pub fn parse(request: &Value) -> Result<Option<Self>, &'static str> {
        const INVALID: &str = "Invalid computer task attribution.";
        let Some(value) = request.get("task").filter(|value| !value.is_null()) else {
            return Ok(None);
        };
        let identifier = |key: &str| -> Result<Option<String>, &'static str> {
            match value.get(key) {
                None => Ok(None),
                Some(Value::String(text)) if !text.is_empty() && text.len() <= 256 => {
                    Ok(Some(text.clone()))
                }
                Some(_) => Err(INVALID),
            }
        };
        Ok(Some(Self {
            thread_id: identifier("threadId")?.ok_or(INVALID)?,
            turn_id: identifier("turnId")?,
            label: value
                .get("label")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        }))
    }

    pub fn key(&self) -> String {
        format!(
            "{}\0{}",
            self.thread_id,
            self.turn_id.as_deref().unwrap_or("")
        )
    }

    /// Whether stopping or ending `self` also covers `other`.
    fn covers(&self, other: &Self) -> bool {
        self.thread_id == other.thread_id
            && (self.turn_id.is_none() || self.turn_id == other.turn_id)
    }

    fn browser_session(&self) -> String {
        format!("saint-browser-{}", self.thread_id)
    }

    /// Where the chat's picture of a page is read. Every read replaces the refs of its session,
    /// so in the agent's own session the picture would take away the refs it is about to use.
    fn preview_session(&self) -> String {
        format!("saint-browser-preview-{}", self.thread_id)
    }

    /// The driver paints this on the agent's cursor and colours it by it.
    fn cursor_session(&self) -> String {
        let printable = |text: &str| -> String {
            text.chars()
                .filter(|c| {
                    !c.is_control()
                        && !matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
                })
                .collect::<String>()
                .trim()
                .to_string()
        };
        let label: String = printable(self.label.as_deref().unwrap_or(""))
            .chars()
            .take(MAX_LABEL_CHARS)
            .collect();
        let mut thread = printable(&self.thread_id);
        if thread.is_empty() {
            thread = "task".to_string();
        }
        if label.is_empty() {
            format!("agent·{thread}")
        } else {
            format!("agent·{label}·{thread}")
        }
    }
}

/// Remembers the most recent entries only.
pub(super) struct Recent<T>(VecDeque<T>);

impl<T> Default for Recent<T> {
    fn default() -> Self {
        Self(VecDeque::new())
    }
}

impl<T: PartialEq> Recent<T> {
    pub fn insert(&mut self, value: T) {
        self.0.retain(|known| known != &value);
        self.0.push_back(value);
        while self.0.len() > MAX_TRACKED {
            self.0.pop_front();
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.0.iter()
    }
}

/// The sessions one running driver holds. Its lock is also the queue: the driver
/// has a single native session, so calls are sent one after another.
#[derive(Default)]
pub(super) struct DriverSessions {
    generation: u64,
    /// The session of calls that belong to no task.
    shared: String,
    opened: bool,
    /// The driver ends every browser session when this connection closes.
    control_id: String,
    control: Option<DriverStream>,
    live_browsers: HashSet<String>,
    ended: HashSet<String>,
    cursors: HashMap<String, Task>,
    cursor_styles: HashMap<String, String>,
    clipboard_owners: HashMap<String, Option<Task>>,
}

impl DriverSessions {
    fn for_generation(generation: u64) -> Self {
        Self {
            generation,
            shared: format!("saint-{}", Uuid::new_v4()),
            control_id: format!("saint-transport-{}", Uuid::new_v4()),
            ..Self::default()
        }
    }

    async fn control_is_alive(&mut self) -> bool {
        let Some(stream) = self.control.as_mut() else {
            return false;
        };
        let mut byte = [0u8; 1];
        // The driver never speaks first here, so a finished read means the end.
        tokio::time::timeout(Duration::ZERO, stream.read(&mut byte))
            .await
            .is_err()
    }
}

fn message_of(error: DriverRpcError) -> String {
    match error {
        DriverRpcError::NotDispatched(message) | DriverRpcError::DispatchedUnknown(message) => {
            message
        }
    }
}

fn succeeded(reply: &Value) -> bool {
    reply.get("ok").and_then(Value::as_bool) == Some(true)
        && reply.pointer("/result/isError").and_then(Value::as_bool) != Some(true)
}

fn structured<'a>(reply: &'a Value, key: &str) -> Option<&'a Value> {
    reply.get("result")?.get("structuredContent")?.get(key)
}

/// The exact page a model looked at, for `browser_observation_required`.
fn browser_page_key(task: &Task, args: &serde_json::Map<String, Value>) -> Option<String> {
    let id = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
    };
    Some(format!(
        "{}\0{}\0{}",
        task.key(),
        id("target_id")?,
        id("tab_id")?
    ))
}

fn is_browser_snapshot(args: &serde_json::Map<String, Value>, reply: &Value) -> bool {
    let snapshot_id = structured(reply, "snapshot_id")
        .or_else(|| structured(reply, "snapshot").and_then(|snapshot| snapshot.get("id")))
        .and_then(Value::as_str);
    structured(reply, "status").and_then(Value::as_str) == Some("ok")
        && structured(reply, "mode").and_then(Value::as_str) == Some("snapshot")
        && ["target_id", "tab_id"].iter().all(|key| {
            args.get(*key).is_some_and(Value::is_string) && structured(reply, key) == args.get(*key)
        })
        && snapshot_id.is_some_and(|id| {
            id.strip_prefix('p').is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            })
        })
        && structured(reply, "refs").is_some_and(Value::is_array)
}

fn is_desktop_observation(name: &str, reply: &Value) -> bool {
    matches!(name, "get_window_state" | "get_desktop_state")
        && structured(reply, "screenshot_frame_valid").and_then(Value::as_bool) != Some(false)
        && (structured(reply, "elements").is_some_and(Value::is_array)
            || reply
                .pointer("/result/content")
                .and_then(Value::as_array)
                .is_some_and(|parts| {
                    parts.iter().any(|part| {
                        part.get("type").and_then(Value::as_str) == Some("image")
                            && part
                                .get("data")
                                .and_then(Value::as_str)
                                .is_some_and(|data| !data.is_empty())
                    })
                }))
}

fn is_clipboard_token(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|token| token.len() == 36 && Uuid::parse_str(token).is_ok())
}

/// Whether a process is part of this application. The driver and the browsers
/// it starts are children of the app too, but they are not part of it.
fn is_own_process(pid: u32, driver: Option<u32>) -> bool {
    let own = std::process::id();
    if pid == own {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        let mut current = pid;
        for _ in 0..64 {
            if Some(current) == driver || current <= 1 {
                return false;
            }
            if current == own {
                return true;
            }
            let Some(parent) = std::fs::read_to_string(format!("/proc/{current}/stat"))
                .ok()
                .and_then(|stat| {
                    // The name in brackets may itself hold spaces and brackets.
                    let rest = stat.rsplit_once(')')?.1.to_string();
                    rest.split_whitespace().nth(1)?.parse::<u32>().ok()
                })
            else {
                return false;
            };
            current = parent;
        }
    }
    let _ = driver;
    false
}

/// How a call ended that the driver did not answer.
enum CallFailure {
    /// Stop, Escape or a pause came in between.
    Interrupted {
        dispatched: bool,
    },
    Failed(DriverRpcError),
    /// The host sent the action itself and cannot tell what became of it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Unanswered(String),
}

#[derive(Clone, Copy)]
struct Call<'a> {
    name: &'a str,
    args: &'a serde_json::Map<String, Value>,
    task: Option<&'a Task>,
    model_observation: bool,
    /// A read of a page for the chat's picture, not for the agent.
    preview: bool,
    mutation: bool,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    foreground: bool,
    epoch: u64,
}

impl CuaDriverHost {
    pub(super) fn refuse(&self, refusal: Refusal) -> String {
        self.build_reply(
            true,
            Some(refusal.tool_result()),
            None,
            Some("not-dispatched"),
        )
    }

    pub(super) fn not_dispatched(&self, message: impl Into<String>) -> String {
        self.build_reply(false, None, Some(message.into()), Some("not-dispatched"))
    }

    fn control_state(&self) -> std::sync::MutexGuard<'_, HostControlState> {
        self.control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Invalidates everything that was read or queued before now.
    fn advance_epoch(&self, ctrl: &mut HostControlState) {
        ctrl.desktop_epoch = ctrl.desktop_epoch.saturating_add(1);
        self.epoch.send_replace(ctrl.desktop_epoch);
    }

    /// The desktop is not available (locked, asleep, another user): stop, and ask
    /// for a fresh look before anything is done to it again.
    pub(super) fn pause_desktop(self: &Arc<Self>, reason: &str) {
        {
            let mut ctrl = self.control_state();
            if !ctrl.desktop_pauses.insert(reason.to_string()) {
                return;
            }
            ctrl.desktop_interruptions = ctrl.desktop_interruptions.saturating_add(1);
            ctrl.desktop_observation_required = true;
            ctrl.browser_observation_required = true;
            self.advance_epoch(&mut ctrl);
        }
        self.interrupt_in_background();
    }

    pub(super) fn resume_desktop(&self, reason: &str) {
        self.control_state().desktop_pauses.remove(reason);
    }

    fn interrupt_in_background(self: &Arc<Self>) {
        let host = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            if let Err(error) = host.interrupt_driver_input().await {
                eprintln!("[saint-desktop-rust] Computer input interrupt failed: {error}");
            }
        });
    }

    /// The person pressed Escape while an agent was using the computer.
    pub(super) fn emergency_stop(self: &Arc<Self>) {
        let driver = self.is_driver_alive();
        {
            let mut ctrl = self.control_state();
            // The host sends some input itself, which no driver has to be alive for.
            if !driver && ctrl.input_task.is_none() {
                return;
            }
            ctrl.desktop_observation_required = true;
            ctrl.browser_observation_required = true;
            ctrl.input_blocked_until = Some(Instant::now() + ESCAPE_INPUT_COOLDOWN);
            self.advance_epoch(&mut ctrl);
        }
        if driver {
            self.interrupt_in_background();
        }
    }

    pub(super) async fn handle_stop(self: &Arc<Self>, task: Option<&Task>) -> String {
        let Some(task) = task else {
            {
                let mut ctrl = self.control_state();
                self.advance_epoch(&mut ctrl);
            }
            return match self.interrupt_driver_input().await {
                Ok(()) => self.build_reply(true, None, None, None),
                Err(error) => {
                    self.build_reply(false, None, Some(error), Some("dispatched-unknown"))
                }
            };
        };
        // Only the input this task has in flight is interrupted: another task
        // that shares the driver keeps working.
        let owns_input = {
            let mut ctrl = self.control_state();
            // Only turns are remembered: the thread itself may use the computer again.
            let stopped: Vec<Task> = ctrl
                .active_tasks
                .values()
                .chain([task])
                .filter(|known| known.turn_id.is_some() && task.covers(known))
                .cloned()
                .collect();
            for task in stopped {
                ctrl.stopped_tasks.insert(task);
            }
            let owns_input = ctrl
                .input_task
                .as_ref()
                .is_some_and(|active| task.covers(active));
            if owns_input {
                self.advance_epoch(&mut ctrl);
            }
            owns_input
        };
        let interrupted = if owns_input {
            self.interrupt_driver_input().await
        } else {
            Ok(())
        };
        self.release_task(task);
        // Hiding the cursor waits for the driver, and a stop must not wait for
        // the action of another task.
        let host = Arc::clone(self);
        let ended = task.clone();
        tauri::async_runtime::spawn(async move { host.hide_cursors(&ended).await });
        match interrupted {
            Ok(()) => self.build_reply(
                true,
                Some(json!({ "stop_scope": if owns_input { "generation" } else { "task" } })),
                None,
                None,
            ),
            Err(error) => self.build_reply(false, None, Some(error), Some("dispatched-unknown")),
        }
    }

    fn task_is_stopped(&self, task: Option<&Task>) -> bool {
        task.is_some_and(|task| {
            self.control_state()
                .stopped_tasks
                .iter()
                .any(|stopped| stopped.key() == task.key())
        })
    }

    pub(super) async fn end_task(self: &Arc<Self>, task: &Task) {
        self.release_task(task);
        self.hide_cursors(task).await;
    }

    fn release_task(self: &Arc<Self>, task: &Task) {
        let idle = {
            let mut ctrl = self.control_state();
            ctrl.active_tasks.retain(|_, active| !task.covers(active));
            let previewed = ctrl
                .preview_target
                .as_ref()
                .and_then(|target| target.thread_id.as_deref())
                == Some(task.thread_id.as_str());
            if previewed
                && !ctrl
                    .active_tasks
                    .values()
                    .any(|active| active.thread_id == task.thread_id)
            {
                ctrl.preview_target = None;
            }
            ctrl.active_tasks.is_empty()
        };
        if idle {
            self.escape.disarm();
            #[cfg(target_os = "linux")]
            {
                let host = Arc::clone(self);
                tauri::async_runtime::spawn(async move { host.real_input.close().await });
            }
        }
    }

    async fn hide_cursors(&self, task: &Task) {
        if !self.is_driver_alive() {
            return;
        }
        let mut sessions = self.sessions.lock().await;
        let ended: Vec<String> = sessions
            .cursors
            .iter()
            .filter(|(_, owner)| task.covers(owner))
            .map(|(label, _)| label.clone())
            .collect();
        for label in ended {
            if self.show_cursor(&label, false).await {
                sessions.cursors.remove(&label);
            }
        }
    }

    /// Closes every browser the driver opened. They outlive a driver that is only killed.
    pub(super) async fn close_browsers(&self) {
        let mut sessions = self.sessions.lock().await;
        for session in std::mem::take(&mut sessions.live_browsers) {
            let request = json!({
                "method": "call",
                "name": "end_session",
                "args": { "session": session },
                "session_id": sessions.control_id,
            });
            let _ = self
                .send_driver_request(&request, false, DRIVER_CANCEL_TIMEOUT)
                .await;
            sessions.ended.insert(session);
        }
    }

    /// Closes the browsers the driver opened for a thread.
    pub(super) async fn end_browser_thread(self: &Arc<Self>, task: &Task) -> String {
        self.end_task(&Task {
            turn_id: None,
            ..task.clone()
        })
        .await;
        if !self.is_driver_alive() {
            return self.build_reply(true, None, None, None);
        }
        let label = task.browser_session();
        let mut sessions = self.sessions.lock().await;
        let preview = task.preview_session();
        if sessions.live_browsers.remove(&preview) {
            sessions.ended.insert(preview.clone());
            let request = json!({
                "method": "call",
                "name": "end_session",
                "args": { "session": preview },
                "session_id": sessions.control_id,
            });
            // It owns no browser, so nothing stays open when this fails.
            let _ = self
                .send_driver_request(&request, false, DRIVER_CANCEL_TIMEOUT)
                .await;
        }
        if !sessions.live_browsers.remove(&label) {
            return self.build_reply(true, None, None, None);
        }
        sessions.ended.insert(label.clone());
        let request = json!({
            "method": "call",
            "name": "end_session",
            "args": { "session": label },
            "session_id": sessions.control_id,
        });
        match self
            .send_driver_request(&request, false, DRIVER_CANCEL_TIMEOUT)
            .await
        {
            Ok(reply) if succeeded(&reply) => self.build_reply(true, None, None, None),
            Ok(reply) => self.build_reply(
                false,
                None,
                Some(
                    reply
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("Cua Driver did not close the browser session.")
                        .to_string(),
                ),
                Some("dispatched-unknown"),
            ),
            Err(error) => self.build_reply(
                false,
                None,
                Some(message_of(error)),
                Some("dispatched-unknown"),
            ),
        }
    }

    async fn show_cursor(&self, session: &str, enabled: bool) -> bool {
        let request = json!({
            "method": "call",
            "name": "set_agent_cursor_enabled",
            "args": { "session": session, "enabled": enabled },
        });
        self.send_driver_request(&request, false, CURSOR_TIMEOUT)
            .await
            .is_ok_and(|reply| succeeded(&reply))
    }

    async fn start_session(&self, session: &str, control: Option<&str>) -> Result<(), String> {
        let mut request = json!({
            "method": "call",
            "name": "start_session",
            "args": { "session": session },
        });
        if let Some(control) = control {
            request["session_id"] = json!(control);
        }
        let reply = self
            .send_driver_request(&request, false, SESSION_TIMEOUT)
            .await
            .map_err(message_of)?;
        if succeeded(&reply) {
            Ok(())
        } else {
            Err("Cua session initialization failed.".to_string())
        }
    }

    async fn open_control_connection(&self, sessions: &mut DriverSessions) -> Result<(), String> {
        if sessions.control_is_alive().await {
            return Ok(());
        }
        sessions.control = None;
        let lost: Vec<String> = sessions.live_browsers.drain().collect();
        sessions.ended.extend(lost);
        let mut stream = self.connect_driver().await.map_err(message_of)?;
        let request = format!(
            "{}\n",
            json!({ "method": "session_begin", "session_id": sessions.control_id })
        );
        let exchange = async {
            stream
                .write_all(request.as_bytes())
                .await
                .map_err(|error| error.to_string())?;
            stream.flush().await.map_err(|error| error.to_string())?;
            let mut line = Vec::new();
            BufReader::new(&mut stream)
                .take(64 * 1024)
                .read_until(b'\n', &mut line)
                .await
                .map_err(|error| error.to_string())?;
            serde_json::from_slice::<Value>(&line)
                .map_err(|_| "session_begin connection closed".to_string())
        };
        let reply = tokio::time::timeout(SESSION_TIMEOUT, exchange)
            .await
            .map_err(|_| "session_begin timed out".to_string())??;
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(reply
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("session_begin refused.")
                .to_string());
        }
        sessions.control = Some(stream);
        Ok(())
    }

    /// Opens the session a call needs, and returns its name.
    async fn open_session(
        &self,
        sessions: &mut DriverSessions,
        call: &Call<'_>,
    ) -> Result<String, String> {
        if is_browser_tool(call.name) {
            if let Some(task) = call.task {
                self.open_control_connection(sessions).await?;
                let label = if call.preview {
                    task.preview_session()
                } else {
                    task.browser_session()
                };
                if sessions.ended.contains(&label) {
                    let control = sessions.control_id.clone();
                    self.start_session(&label, Some(&control)).await?;
                    sessions.ended.remove(&label);
                }
                return Ok(label);
            }
        }
        if !sessions.opened {
            let shared = sessions.shared.clone();
            self.start_session(&shared, None).await?;
            // The driver of a platform without the overlay refuses this, which
            // only means that there is no cursor to tune.
            let _ = self
                .send_driver_request(
                    &json!({
                        "method": "call",
                        "name": "set_agent_cursor_motion",
                        "args": { "session": shared, "glide_duration_ms": 100, "dwell_after_click_ms": 0 },
                    }),
                    false,
                    DRIVER_CANCEL_TIMEOUT,
                )
                .await;
            sessions.opened = true;
        }
        let Some(task) = call.task else {
            return Ok(sessions.shared.clone());
        };
        let label = task.cursor_session();
        if sessions.ended.contains(&label) {
            self.start_session(&label, None).await?;
            sessions.ended.remove(&label);
            sessions.cursor_styles.remove(&label);
            sessions.cursors.remove(&label);
        }
        self.apply_cursor_style(sessions, &label).await;
        if sessions.cursors.contains_key(&label) || self.show_cursor(&label, true).await {
            sessions.cursors.insert(label.clone(), task.clone());
        }
        Ok(label)
    }

    /// The colours of Settings belong to each cursor: the driver starts a new one
    /// with its own colours. A refused colour never costs the action anything.
    async fn apply_cursor_style(&self, sessions: &mut DriverSessions, label: &str) {
        let style = read_agent_cursor_preference(&self.paths.agent_cursor_preference_path)
            .and_then(|style| serde_json::to_value(style).ok());
        let wanted = style.as_ref().map(ToString::to_string).unwrap_or_default();
        let applied = sessions.cursor_styles.get(label).map_or("", String::as_str);
        if wanted == applied {
            return;
        }
        let mut args = match style {
            Some(Value::Object(style)) => style,
            _ => serde_json::Map::new(),
        };
        args.insert("session".into(), json!(label));
        let request = json!({ "method": "call", "name": "set_agent_cursor_style", "args": args });
        if self
            .send_driver_request(&request, false, DRIVER_CANCEL_TIMEOUT)
            .await
            .is_ok_and(|reply| succeeded(&reply))
        {
            sessions.cursor_styles.insert(label.to_string(), wanted);
        }
    }

    async fn restore_clipboard(&self, token: &str, task: Option<&Task>) -> String {
        const NOTHING_SAVED: &str = "No saved clipboard belongs to this task in the live driver.";
        let mut sessions = self.sessions.lock().await;
        let owner = sessions.clipboard_owners.get(token);
        let owned = self.is_driver_alive()
            && sessions.generation == self.control_state().generation
            && owner.is_some_and(|owner| owner.as_ref() == task);
        if !owned {
            return self.not_dispatched(NOTHING_SAVED);
        }
        let request = json!({
            "method": "call",
            "name": "clipboard_write",
            "args": { "restore_token": token, "session": sessions.shared },
        });
        match self
            .send_driver_request(&request, true, DRIVER_CANCEL_TIMEOUT)
            .await
        {
            Ok(reply) => {
                if succeeded(&reply)
                    && structured(&reply, "clipboard_restored").is_some_and(Value::is_boolean)
                {
                    sessions.clipboard_owners.remove(token);
                }
                self.relay(&reply)
            }
            Err(error) => self.driver_error(error),
        }
    }

    pub(super) fn driver_error(&self, error: DriverRpcError) -> String {
        match error {
            DriverRpcError::NotDispatched(message) => self.not_dispatched(message),
            DriverRpcError::DispatchedUnknown(message) => {
                self.build_reply(false, None, Some(message), Some("dispatched-unknown"))
            }
        }
    }

    pub(super) fn relay(&self, reply: &Value) -> String {
        if reply.get("ok").and_then(Value::as_bool) == Some(true) {
            let result = reply.get("result").cloned().unwrap_or_else(|| json!({}));
            return self.build_reply(true, Some(result), None, None);
        }
        self.build_reply(
            false,
            None,
            Some(
                reply
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("Cua Driver call failed.")
                    .to_string(),
            ),
            Some(
                reply
                    .get("effect")
                    .and_then(Value::as_str)
                    .unwrap_or("not-dispatched"),
            ),
        )
    }

    /// The stop key must work before an agent changes anything in a browser.
    fn arm_stop_key(self: &Arc<Self>) {
        let host = Arc::downgrade(self);
        self.escape.arm(Arc::new(move || {
            if let Some(host) = host.upgrade() {
                host.emergency_stop();
            }
        }));
    }

    fn stop_key_state(&self) -> MonitorState {
        #[cfg(test)]
        if self.test_stop_key.load(Ordering::SeqCst) {
            return MonitorState::Ready;
        }
        self.escape.state()
    }

    pub(super) async fn handle_call(
        self: &Arc<Self>,
        request: &Value,
        task: Option<Task>,
    ) -> String {
        let empty = serde_json::Map::new();
        let name = request.get("name").and_then(Value::as_str).unwrap_or("");
        let args = request
            .get("args")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let foreground = request.get("deliveryMode").and_then(Value::as_str) == Some("foreground");
        let linux = cfg!(target_os = "linux");

        if name == "clipboard_write" && args.contains_key("restore_token") {
            return match is_clipboard_token(args.get("restore_token")) {
                Some(token) if args.len() == 1 => {
                    self.restore_clipboard(token, task.as_ref()).await
                }
                _ => self.not_dispatched("Clipboard cleanup accepts only a valid restore token."),
            };
        }
        if !is_known_tool(name) {
            return self.not_dispatched("Unsupported computer host request.");
        }
        if self.task_is_stopped(task.as_ref()) {
            return self.not_dispatched(STOPPED_BY_USER);
        }
        let browser = is_browser_tool(name);
        if !linux && is_control_action(name, args) {
            return self.refuse(control_action_refusal());
        }
        if browser && task.is_none() {
            return self.not_dispatched("Computer browser calls require task attribution.");
        }
        if linux && !browser {
            if let Some(refusal) = linux_refusal(name, args, foreground, false) {
                return self.refuse(refusal);
            }
        }
        if browser || name == "kill_app" || is_input_tool(name) {
            let own = args
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|pid| u32::try_from(pid).ok())
                .is_some_and(|pid| is_own_process(pid, self.current_driver_pid()));
            if own {
                return self.refuse(self_target_refusal(browser));
            }
        }
        let mutation = is_action_tool(name) || is_browser_mutation(name);
        let call = {
            let mut ctrl = self.control_state();
            if !ctrl.desktop_pauses.is_empty() {
                drop(ctrl);
                return self.refuse(paused_refusal(true));
            }
            if mutation && ctrl.admission_closed {
                let reason = ctrl
                    .admission_closed_reason
                    .clone()
                    .unwrap_or_else(|| "Computer admission is closed.".to_string());
                drop(ctrl);
                return self.not_dispatched(reason);
            }
            if let Some(task) = &task {
                ctrl.active_tasks.insert(task.key(), task.clone());
            }
            Call {
                name,
                args,
                task: task.as_ref(),
                model_observation: request.get("modelObservation").and_then(Value::as_bool)
                    == Some(true),
                preview: name == "get_browser_state"
                    && request.get("preview").and_then(Value::as_bool) == Some(true),
                mutation,
                foreground,
                epoch: ctrl.desktop_epoch,
            }
        };
        let changes_browser = browser && !browser_call_is_read_only(name, args);
        if task.is_some()
            && (is_action_tool(name) || changes_browser || call.model_observation)
            && name != "check_permissions"
        {
            self.arm_stop_key();
        }

        // The desktop may ask the person here, for minutes, and other chats go on meanwhile.
        #[cfg(target_os = "linux")]
        if linux_input::is_wayland() && is_real_input(name, args, foreground) {
            if let Some(refusal) = self.recovery_refusal(&call) {
                return self.refuse(refusal);
            }
            if let Err(refusal) = self.input_plan(&call) {
                return self.refuse(refusal);
            }
            let mut epoch = self.epoch.subscribe();
            let opened = tokio::select! {
                opened = self.real_input.open(self.stops_input()) => opened,
                () = self.until_stopped(&call) => return self.not_dispatched(CANCELLED),
                _ = epoch.wait_for(|now| *now != call.epoch) => {
                    return self.not_dispatched(CANCELLED);
                }
            };
            if let Err(refusal) = opened {
                return self.refuse(refusal);
            }
        }

        let queued = Instant::now();
        let mut sessions = self.sessions.lock().await;
        if self.control_state().desktop_epoch != call.epoch || self.task_is_stopped(task.as_ref()) {
            return self.not_dispatched(CANCELLED);
        }
        // The server has hung up by now, and the agent was told that nothing answered.
        if mutation && !foreground && queued.elapsed() > SERVER_WAITS {
            return self.not_dispatched("The computer was busy for too long. Nothing was sent.");
        }
        if let Err(error) = self.ensure_driver_ready_and_handshaken().await {
            return self.not_dispatched(message_of(error));
        }
        let (generation, browser_input_control, cleanup_pending) = {
            let ctrl = self.control_state();
            (
                ctrl.generation,
                ctrl.metadata.browser_input_control,
                ctrl.input_cleanup_pending,
            )
        };
        if sessions.shared.is_empty() || sessions.generation != generation {
            *sessions = DriverSessions::for_generation(generation);
        }
        if linux && browser {
            if let Some(refusal) = linux_refusal(name, args, foreground, browser_input_control) {
                return self.refuse(refusal);
            }
            if changes_browser {
                if let Some(problem) = browser_stop_problem(self.stop_key_state()) {
                    return self.refuse(input_monitor_refusal(problem));
                }
            }
        }
        // Typing and clicking wait for a stop key everywhere. A browser of the driver's own does
        // not outside Linux, as before.
        if !linux && is_input_tool(name) {
            if let MonitorState::Unavailable(problem) = self.stop_key_state() {
                return self.refuse(stop_key_refusal(problem));
            }
        }
        #[cfg(target_os = "windows")]
        if matches!(name, "set_value" | "type_text" | "press_key" | "hotkey") {
            let window = args.get("window_id").and_then(Value::as_u64);
            if windows_input::asks_for_a_password(window.unwrap_or(0)).await {
                return self.refuse(Refusal::new(
                    "protected_field",
                    "This window has a password field, or did not say whether it has one, so typing into it is the user's. Hand this step back to the user. Nothing was sent.",
                ));
            }
        }
        if mutation && cleanup_pending {
            if let Err(error) = self.interrupt_driver_input().await {
                return self.not_dispatched(error);
            }
        }
        if let Some(refusal) = self.recovery_refusal(&call) {
            return self.refuse(refusal);
        }

        #[cfg(target_os = "linux")]
        let own = self.through_accessibility(&call).await;
        #[cfg(not(target_os = "linux"))]
        let own = None;
        let reply = match own {
            Some(reply) => reply,
            None => match self.as_the_driver_counts(&call).await {
                Ok(None) => self.dispatch(&mut sessions, &call).await,
                Ok(Some(args)) => {
                    let renamed = Call {
                        args: &args,
                        ..call
                    };
                    let mut reply = self.dispatch(&mut sessions, &renamed).await;
                    if let Ok(reply) = &mut reply {
                        if structured(reply, "window_id").is_some() {
                            reply["result"]["structuredContent"]["window_id"] =
                                call.args["window_id"].clone();
                        }
                    }
                    reply
                }
                Err(refusal) => return self.refuse(refusal),
            },
        };
        #[cfg(target_os = "linux")]
        let reply = self.corrected(&call, reply).await;
        drop(sessions);
        match reply {
            Ok(reply) => {
                if let Err(refusal) = self.record_reply(&call, &reply) {
                    return self.refuse(refusal);
                }
                if let Some(result) = reply.get("result").filter(|_| succeeded(&reply)) {
                    self.update_preview_target_and_emit(request, result);
                }
                self.relay(&reply)
            }
            Err(CallFailure::Interrupted { dispatched }) => self.build_reply(
                false,
                None,
                Some(if dispatched {
                    "Computer input was interrupted while the action was running.".to_string()
                } else {
                    CANCELLED.to_string()
                }),
                Some(if dispatched && mutation {
                    "dispatched-unknown"
                } else {
                    "not-dispatched"
                }),
            ),
            Err(CallFailure::Unanswered(message)) => {
                self.build_reply(false, None, Some(message), Some("dispatched-unknown"))
            }
            Err(CallFailure::Failed(error)) => {
                // A driver that failed to answer may still hold keys or buttons
                // down, so it is replaced only after it confirmed the release.
                if let Err(cleanup) = self.retire_driver().await {
                    let detail = format!("{}; {cleanup}", message_of(error));
                    return self.build_reply(
                        false,
                        None,
                        Some(detail),
                        Some(if mutation {
                            "dispatched-unknown"
                        } else {
                            "not-dispatched"
                        }),
                    );
                }
                self.driver_error(error)
            }
        }
    }

    /// After a stop, a lock or Escape, a call must wait for a fresh look.
    fn recovery_refusal(&self, call: &Call<'_>) -> Option<Refusal> {
        let ctrl = self.control_state();
        if !ctrl.desktop_pauses.is_empty() {
            return Some(paused_refusal(true));
        }
        if let Some(until) = ctrl.input_blocked_until.filter(|_| call.mutation) {
            let now = Instant::now();
            if until > now {
                return Some(interrupted_refusal((until - now).as_secs_f64()));
            }
        }
        let desktop_blocked = ctrl.desktop_observation_required
            // Launching names an app, not something on the screen.
            && ((is_action_tool(call.name) && call.name != "launch_app")
                || call.name == "check_input_ready");
        let browser_blocked = ctrl.browser_observation_required
            && is_browser_mutation(call.name)
            && !is_isolated_browser_setup(call.name, call.args)
            && !call
                .task
                .and_then(|task| browser_page_key(task, call.args))
                .is_some_and(|key| ctrl.seen_pages.get(&key) == Some(&ctrl.desktop_epoch));
        (desktop_blocked || browser_blocked).then(|| paused_refusal(false))
    }

    /// Runs what this host does better than the driver: reading the controls of a window, acting
    /// on one of them, and opening an app. `None` leaves the call to the driver.
    #[cfg(target_os = "linux")]
    async fn through_accessibility(
        self: &Arc<Self>,
        call: &Call<'_>,
    ) -> Option<Result<Value, CallFailure>> {
        let number = |key: &str| call.args.get(key).and_then(Value::as_u64);
        let answer = |structured: Value| json!({ "ok": true, "result": { "content": [], "structuredContent": structured } });
        let refused = |refusal: Refusal| json!({ "ok": true, "result": refusal.tool_result() });
        let mut epoch = self.epoch.subscribe();
        if call.name == "get_window_state" {
            let flag = |key: &str| call.args.get(key).and_then(Value::as_bool);
            if flag("include_accessibility_tree") == Some(false)
                || flag("include_screenshot") != Some(false)
            {
                return None;
            }
            let pid = u32::try_from(number("pid")?).ok()?;
            let limit = usize::try_from(number("max_elements").unwrap_or(1_024)).ok()?;
            let read = self.access.read_window(pid, number("window_id")?, limit);
            return tokio::select! {
                // The driver may still know a window that this route cannot name.
                state = read => match state {
                    Ok(state) => Some(Ok(answer(state))),
                    Err(refusal) if refusal.code == "app_not_answering" => {
                        Some(Ok(refused(refusal)))
                    }
                    Err(_) => None,
                },
                _ = epoch.wait_for(|now| *now != call.epoch) => {
                    Some(Err(CallFailure::Interrupted { dispatched: false }))
                }
            };
        }
        if call.name == "launch_app" {
            if !self.begin_input(call) {
                return Some(Err(CallFailure::Interrupted { dispatched: false }));
            }
            self.control_state().input_task = None;

            let app = call
                .args
                .get("app")
                .and_then(Value::as_str)
                .unwrap_or_default();
            return Some(Ok(match linux_apps::launch(app.to_string()).await {
                Ok(opened) => answer(opened),
                Err(refusal) => refused(refusal),
            }));
        }
        if is_real_input(call.name, call.args, call.foreground) {
            if !self.begin_input(call) {
                return Some(Err(CallFailure::Interrupted { dispatched: false }));
            }
            let used = self.use_real_input(call).await;
            self.control_state().input_task = None;
            return Some(match used {
                Ok(Err(refusal)) => Ok(refused(refusal)),
                Ok(Ok(sent)) => Ok(answer(sent)),
                Err(failure) => Err(failure),
            });
        }
        if !is_control_action(call.name, call.args) {
            return None;
        }
        let value = call.args.get("value").and_then(Value::as_str);
        if value.is_some() != (call.name == "set_value") {
            let refusal = Refusal::new("invalid_arguments", "Only set_value takes a value.");
            return Some(Ok(refused(refusal)));
        }
        let driver = self.current_driver_pid();
        let prepare = self
            .access
            .prepare(call.args, value, |pid| is_own_process(pid, driver));
        let prepared = tokio::select! {
            prepared = prepare => match prepared {
                Ok(prepared) => prepared,
                Err(refusal) => return Some(Ok(refused(refusal))),
            },
            _ = epoch.wait_for(|now| *now != call.epoch) => {
                return Some(Err(CallFailure::Interrupted { dispatched: false }));
            }
        };
        if !self.begin_input(call) {
            return Some(Err(CallFailure::Interrupted { dispatched: false }));
        }

        let outcome = tokio::select! {
            outcome = self.access.perform(prepared) => Some(outcome),
            _ = epoch.wait_for(|now| *now != call.epoch) => None,
        };
        self.control_state().input_task = None;
        Some(match outcome {
            None => Err(CallFailure::Interrupted { dispatched: true }),
            Some(Ok(effect)) => Ok(answer(effect)),
            Some(Err(Problem::Refused(refusal))) => Ok(refused(refusal)),
            Some(Err(Problem::Unknown(message))) => {
                Ok(json!({ "ok": false, "error": message, "effect": "dispatched-unknown" }))
            }
        })
    }

    /// Notes whose input is sent now, so that a stop reaches it. A stop that came before wins.
    #[cfg(target_os = "linux")]
    fn begin_input(&self, call: &Call<'_>) -> bool {
        let mut ctrl = self.control_state();
        let stopped = call.task.is_some_and(|task| {
            let mut stopped = ctrl.stopped_tasks.iter();
            stopped.any(|stopped| stopped.key() == task.key())
        });
        if stopped || ctrl.desktop_epoch != call.epoch {
            return false;
        }
        ctrl.input_task = call.task.cloned();
        true
    }

    /// Uses the person's own pointer or keyboard.
    #[cfg(target_os = "linux")]
    async fn use_real_input(
        self: &Arc<Self>,
        call: &Call<'_>,
    ) -> Result<Result<Value, Refusal>, CallFailure> {
        macro_rules! or_refuse {
            ($checked:expr) => {
                match $checked {
                    Ok(value) => value,
                    Err(refusal) => return Ok(Err(refusal)),
                }
            };
        }
        let wayland = linux_input::is_wayland();
        if !wayland {
            if let MonitorState::Unavailable(problem) = self.stop_key_state() {
                return Ok(Err(stop_key_refusal(problem)));
            }
            if call.name == "press_key" && linux_input::is_escape(call.args) {
                return Ok(Err(Refusal::new(
                    "key_reserved",
                    "Escape is the key that stops you, so it cannot be sent here. Use a Cancel or Close control instead. Nothing was sent.",
                )));
            }
        }
        let (plan, picture) = or_refuse!(self.input_plan(call));
        let mut epoch = self.epoch.subscribe();
        let ready = async {
            let stop_key = self.real_input.open(self.stops_input()).await?;
            let mut keyboard = None;
            if matches!(call.name, "type_text" | "press_key") {
                keyboard = Some(self.access.keyboard_is_at(call.args).await?);
            } else {
                self.step_aside().await;
            }
            self.access.no_prompt_is_open().await?;
            Ok((stop_key, keyboard))
        };
        // The desktop's own question can stay open for long, and a stop must not wait for it.
        let ready = tokio::select! {
            ready = ready => ready,
            _ = epoch.wait_for(|now| *now != call.epoch) => {
                return Err(CallFailure::Interrupted { dispatched: false });
            }
        };
        let (stop_key, keyboard) = or_refuse!(ready);
        let look = || -> linux_input::LookResult<'_> {
            Box::pin(async {
                match &keyboard {
                    Some(keyboard) => self.access.keyboard_stays_at(keyboard, call.args).await,
                    None => Ok(()),
                }
            })
        };
        let screens = self.screens();
        let end = self
            .real_input
            .run(plan, picture, epoch, call.epoch, screens, &look);
        let end = end.await;

        match or_refuse!(end) {
            linux_input::End::Done => Ok(Ok(linux_input::sent(stop_key))),
            linux_input::End::Stopped(dispatched) => Err(CallFailure::Interrupted { dispatched }),
            linux_input::End::Moved(reason) => Err(CallFailure::Unanswered(format!(
                "Only the first part of the text was typed. {reason} Look at the desktop to see how far it came, and do not repeat the whole text."
            ))),
            linux_input::End::Failed(error) => {
                Err(CallFailure::Unanswered(format!(
                    "The desktop did not take all of the input: {error}. Look at it before deciding what to do next, and do not repeat the action."
                )))
            }
        }
    }

    /// The steps of the input, and the size of the picture its places were taken from.
    #[cfg(target_os = "linux")]
    fn input_plan(
        &self,
        call: &Call<'_>,
    ) -> Result<(linux_input::Plan, Option<(f64, f64)>), Refusal> {
        let picture = {
            let ctrl = self.control_state();
            ctrl.screen_picture
                .filter(|(_, epoch)| *epoch == ctrl.desktop_epoch)
        };
        let picture = picture.map(|(size, _)| size);
        linux_input::Plan::new(call.name, call.args, picture).map(|plan| (plan, picture))
    }

    #[cfg(target_os = "linux")]
    fn stops_input(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let host = Arc::downgrade(self);
        Arc::new(move || {
            if let Some(host) = host.upgrade() {
                host.emergency_stop();
            }
        })
    }

    /// Ends once the chat of this call was stopped. Before its input starts, a stop changes
    /// nothing else.
    #[cfg(target_os = "linux")]
    async fn until_stopped(&self, call: &Call<'_>) {
        while !self.task_is_stopped(call.task) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// How many screens there are. Not knowing counts as several.
    #[cfg(target_os = "linux")]
    fn screens(&self) -> usize {
        let app = self.app_handle.lock().ok().and_then(|app| app.clone());
        app.map_or(1, |app| {
            app.available_monitors().map_or(2, |screens| screens.len())
        })
    }

    /// Takes Saint's windows out of the way, so that no click of an agent can land on them, least
    /// of all on the answer to its own question.
    #[cfg(target_os = "linux")]
    async fn step_aside(&self) {
        let app = self.app_handle.lock().ok().and_then(|app| app.clone());
        let Some(app) = app else { return };
        use tauri::Manager as _;
        for window in app.windows().values() {
            let _ = window.minimize();
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    /// The arguments with the number the driver has for the window now, when it differs from the
    /// one the agent was given.
    async fn as_the_driver_counts(
        &self,
        call: &Call<'_>,
    ) -> Result<Option<serde_json::Map<String, Value>>, Refusal> {
        #[cfg(target_os = "linux")]
        {
            let number = |key: &str| call.args.get(key).and_then(Value::as_u64);
            let pid = number("pid").and_then(|pid| u32::try_from(pid).ok());
            let (Some(pid), Some(id)) = (pid, number("window_id")) else {
                return Ok(None);
            };
            let Some(now) = self.access.driver_id(pid, id).await.transpose()? else {
                return Ok(None);
            };
            let mut args = call.args.clone();
            args.insert("window_id".into(), json!(now));
            Ok(Some(args))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = call;
            Ok(None)
        }
    }

    #[cfg(target_os = "linux")]
    async fn corrected(
        self: &Arc<Self>,
        call: &Call<'_>,
        reply: Result<Value, CallFailure>,
    ) -> Result<Value, CallFailure> {
        let mut reply = reply?;
        if !succeeded(&reply) {
            return Ok(reply);
        }
        let elements = structured(&reply, "elements").and_then(Value::as_array);
        let unnamed = elements.is_some_and(|all| all.iter().all(|one| one.get("ref").is_none()));
        if call.name == "get_window_state" && unnamed {
            // The driver took the picture; the controls come from here, with their refs.
            let mut args = call.args.clone();
            args.insert("include_screenshot".into(), json!(false));
            let read = Call {
                args: &args,
                ..*call
            };
            if let Some(Ok(own)) = self.through_accessibility(&read).await {
                for key in ["elements", "elements_complete"] {
                    if let Some(value) = structured(&own, key) {
                        reply["result"]["structuredContent"][key] = value.clone();
                    }
                }
            }
            return Ok(reply);
        }
        if call.name != "list_windows" {
            return Ok(reply);
        }
        let rows = structured(&reply, "windows").and_then(Value::as_array);
        let rows = rows.cloned().unwrap_or_default();
        if let Some(shown) = self.access.correct_list(&rows).await {
            reply["result"]["structuredContent"] = shown;
        }
        Ok(reply)
    }

    async fn dispatch(
        &self,
        sessions: &mut DriverSessions,
        call: &Call<'_>,
    ) -> Result<Value, CallFailure> {
        let mut epoch = self.epoch.subscribe();
        for attempt in 0..2 {
            let session = tokio::select! {
                opened = self.open_session(sessions, call) => opened.map_err(|message| {
                    CallFailure::Failed(DriverRpcError::NotDispatched(message))
                })?,
                _ = epoch.wait_for(|now| *now != call.epoch) => {
                    return Err(CallFailure::Interrupted { dispatched: false });
                }
            };
            if self.task_is_stopped(call.task) {
                return Err(CallFailure::Interrupted { dispatched: false });
            }
            let mut args = call.args.clone();
            args.insert("session".into(), json!(session));
            let mut request = serde_json::Map::new();
            request.insert("method".into(), json!("call"));
            request.insert("name".into(), json!(call.name));
            request.insert("args".into(), Value::Object(args));
            let browser = is_browser_tool(call.name);
            if browser {
                request.insert("session_id".into(), json!(sessions.control_id));
                sessions.live_browsers.insert(session.clone());
            }
            if call.name == "clipboard_write"
                && call.args.get("preserve").and_then(Value::as_bool) == Some(true)
            {
                // Noted before it is sent: a lost answer must not strand the original.
                if let Some(token) = is_clipboard_token(call.args.get("preserve_token")) {
                    if sessions.clipboard_owners.len() >= MAX_TRACKED {
                        sessions.clipboard_owners.clear();
                    }
                    sessions
                        .clipboard_owners
                        .insert(token.to_string(), call.task.cloned());
                }
            }
            {
                let mut ctrl = self.control_state();
                if ctrl.desktop_epoch != call.epoch {
                    return Err(CallFailure::Interrupted { dispatched: false });
                }
                if call.mutation {
                    let patched = ctrl.metadata.native_revision.is_some()
                        || ctrl.metadata.browser_input_control;
                    if patched {
                        request.insert(
                            "expected_input_epoch".into(),
                            json!(ctrl.metadata.input_epoch),
                        );
                    }
                    ctrl.input_task = call.task.cloned();
                    ctrl.unanswered_input = true;
                }
            }
            let request = Value::Object(request);
            let outcome = tokio::select! {
                reply = self.send_driver_request(&request, call.mutation, DRIVER_REQUEST_TIMEOUT) => {
                    Some(reply)
                }
                _ = epoch.wait_for(|now| *now != call.epoch) => None,
            };
            if call.mutation {
                self.control_state().input_task = None;
            }
            let reply = match outcome {
                None => return Err(CallFailure::Interrupted { dispatched: true }),
                Some(Err(error)) => return Err(CallFailure::Failed(error)),
                Some(Ok(reply)) => reply,
            };
            if call.mutation {
                self.control_state().unanswered_input = false;
            }
            if structured(&reply, "input_cleanup_unconfirmed").and_then(Value::as_bool)
                == Some(true)
            {
                self.control_state().input_cleanup_pending = true;
            }
            if is_session_death(&reply) {
                sessions.live_browsers.remove(&session);
                if call.task.is_some() {
                    sessions.ended.insert(session);
                } else {
                    sessions.shared = format!("saint-{}", Uuid::new_v4());
                    sessions.opened = false;
                }
                if attempt == 0 {
                    continue;
                }
            }
            return Ok(reply);
        }
        Err(CallFailure::Failed(DriverRpcError::NotDispatched(
            CANCELLED.to_string(),
        )))
    }

    /// Learns from an answer whether the agent has seen the current state.
    fn record_reply(&self, call: &Call<'_>, reply: &Value) -> Result<(), Refusal> {
        let mut ctrl = self.control_state();
        let focus_lost = [
            structured(reply, "code"),
            reply.pointer("/result/structuredContent/diagnostics/error_code"),
        ]
        .into_iter()
        .flatten()
        .any(|code| code.as_str() == Some("focus_restore_failed"));
        if call.mutation && focus_lost {
            ctrl.desktop_observation_required = true;
            self.advance_epoch(&mut ctrl);
            return Ok(());
        }
        if ctrl.desktop_epoch != call.epoch {
            // What was read describes the desktop before the interruption.
            return if is_read_tool(call.name) || call.name == "get_browser_state" {
                Err(paused_refusal(!ctrl.desktop_pauses.is_empty()))
            } else {
                Ok(())
            };
        }
        let blocked = ctrl
            .input_blocked_until
            .is_some_and(|until| until > Instant::now());
        if call.model_observation && !blocked && succeeded(reply) {
            if is_desktop_observation(call.name, reply) {
                ctrl.desktop_observation_required = false;
            }
            if call.name == "get_desktop_state" && call.model_observation {
                let side = |key: &str| structured(reply, key).and_then(Value::as_f64);
                let size = side("screenshot_width").zip(side("screenshot_height"));
                let epoch = ctrl.desktop_epoch;
                ctrl.screen_picture = size.map(|size| (size, epoch));
            }
            if call.name == "get_browser_state" && is_browser_snapshot(call.args, reply) {
                if let Some(key) = call.task.and_then(|task| browser_page_key(task, call.args)) {
                    if ctrl.seen_pages.len() >= MAX_TRACKED {
                        ctrl.seen_pages.clear();
                    }
                    let epoch = ctrl.desktop_epoch;
                    ctrl.seen_pages.insert(key, epoch);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(value: Value) -> Task {
        Task::parse(&json!({ "task": value })).unwrap().unwrap()
    }

    #[test]
    fn a_task_names_the_thread_on_its_cursor() {
        let labelled =
            task(json!({ "threadId": "t1", "turnId": "u1", "label": " Fix\u{200b} it\n" }));
        assert_eq!(labelled.cursor_session(), "agent·Fix it·t1");
        assert_eq!(labelled.browser_session(), "saint-browser-t1");
        assert_eq!(
            task(json!({ "threadId": "t1" })).cursor_session(),
            "agent·t1"
        );
        assert!(Task::parse(&json!({ "task": { "turnId": "u1" } })).is_err());
        assert!(Task::parse(&json!({ "task": { "threadId": "" } })).is_err());
        assert_eq!(Task::parse(&json!({})), Ok(None));
    }

    #[test]
    fn stopping_a_thread_covers_its_turns_and_a_turn_only_itself() {
        let thread = task(json!({ "threadId": "t1" }));
        let turn = task(json!({ "threadId": "t1", "turnId": "u1" }));
        let next = task(json!({ "threadId": "t1", "turnId": "u2" }));
        assert!(thread.covers(&turn));
        assert!(!turn.covers(&thread));
        assert!(!turn.covers(&next));
        assert!(!thread.covers(&task(json!({ "threadId": "t2", "turnId": "u1" }))));
    }

    #[test]
    fn only_a_snapshot_of_the_same_page_counts_as_a_look() {
        let args = json!({ "target_id": "a", "tab_id": "b" });
        let args = args.as_object().unwrap();
        let reply = |tab: &str, id: &str| {
            json!({ "ok": true, "result": { "structuredContent": {
                "status": "ok", "mode": "snapshot", "target_id": "a", "tab_id": tab,
                "snapshot_id": id, "refs": [],
            } } })
        };
        assert!(is_browser_snapshot(args, &reply("b", "p12")));
        assert!(!is_browser_snapshot(args, &reply("c", "p12")));
        assert!(!is_browser_snapshot(args, &reply("b", "x")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_app_and_its_children_are_own_processes_but_the_driver_is_not() {
        let own = std::process::id();
        assert!(is_own_process(own, None));
        assert!(!is_own_process(1, None));
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        assert!(is_own_process(child.id(), None));
        assert!(!is_own_process(child.id(), Some(child.id())));
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
