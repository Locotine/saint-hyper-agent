//! `computer_*`: the desktop and a separate browser for a turn that asked for Computer
//! (TypeScript `computerTools.ts`, `computerBrowserTools.ts` and `computerBrowserEffect.ts`).
//! `crate::computer` decides who may call them and talks to the desktop app; this module
//! checks arguments, maps them to the driver's and shapes the answers.
//!
//! `computer_input.rs` holds the tools that act on desktop apps.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::browser_tools::{fits, workspace_of};
use super::computer_guidance::CHAPTERS;
use super::{load_tools, GatewayCaller, GatewayTool, ToolGroup};
use crate::computer::{ActionError, Answer, AuditEntry, Computer};
use crate::rpc::observation;
use crate::AppState;

#[path = "computer_input.rs"]
mod input;

use input::{Os, OS};

const DEFINITIONS: &str = include_str!("computer_tools.json");

const BROWSER_PREFIX: &str = "computer_browser_";

const MAX_ELEMENTS: usize = 200;
const MAX_WINDOWS: usize = 512;
const MAX_CLIPBOARD_CHARS: usize = 16_384;
const MAX_WAIT_MS: u64 = 10_000;
const POLL: Duration = Duration::from_millis(150);
/// How long a window must stay the same to count as settled.
const QUIET: Duration = Duration::from_millis(300);
const NO_CONTROLS: &str = "This window exposes no labeled controls, so its state cannot be compared. Use a fixed wait and a screenshot.";
const MAX_IMAGE_SIDE: u64 = 1536;
const LISTED_TABS: usize = 10;
const TARGETS_PER_THREAD: usize = 4;
const MAX_THREADS: usize = 32;

pub(super) fn tools() -> Vec<GatewayTool> {
    load_tools(DEFINITIONS, ToolGroup::Computer)
}

static RULES: LazyLock<HashMap<String, Value>> = LazyLock::new(|| {
    let tools: Vec<Value> = serde_json::from_str(DEFINITIONS).unwrap_or_default();
    tools
        .into_iter()
        .map(|tool| (tool["name"].as_str().unwrap_or_default().to_string(), tool))
        .collect()
});

pub(crate) fn is_computer_tool(name: &str) -> bool {
    RULES.contains_key(name)
}

/// What a thread saw, so it can leave out an id or ask only for what changed.
#[derive(Default)]
pub(crate) struct ComputerMemory {
    threads: VecDeque<(String, ThreadMemory)>,
}

#[derive(Default)]
struct ThreadMemory {
    /// The tabs of each bound browser, newest last.
    targets: VecDeque<(String, Vec<Value>)>,
    /// The process of each named browser profile this thread opened.
    profiles: VecDeque<(String, Vec<Value>)>,
    /// The controls of the last read, by window and filter.
    elements: VecDeque<(String, Vec<Value>)>,
    /// The width and height of the last picture of each window, in which places are given.
    pictures: VecDeque<(String, Vec<Value>)>,
}

impl ComputerMemory {
    fn thread(&mut self, thread_id: &str) -> &mut ThreadMemory {
        let at = self.threads.iter().position(|(id, _)| id == thread_id);
        let memory = at.and_then(|at| self.threads.remove(at));
        let memory = memory.unwrap_or_else(|| (thread_id.to_string(), ThreadMemory::default()));
        if self.threads.len() >= MAX_THREADS {
            self.threads.pop_front();
        }
        self.threads.push_back(memory);
        &mut self.threads.back_mut().expect("just added").1
    }

    pub fn forget(&mut self, thread_id: &str) {
        self.threads.retain(|(id, _)| id != thread_id);
    }
}

/// Puts `value` under `key` as the newest entry and returns the one it replaces.
fn remember(
    list: &mut VecDeque<(String, Vec<Value>)>,
    key: &str,
    value: Vec<Value>,
) -> Option<Vec<Value>> {
    let at = list.iter().position(|(known, _)| known == key);
    let before = at.and_then(|at| list.remove(at)).map(|(_, value)| value);
    if list.len() >= TARGETS_PER_THREAD {
        list.pop_front();
    }
    list.push_back((key.to_string(), value));
    before
}

fn memory(state: &AppState) -> std::sync::MutexGuard<'_, ComputerMemory> {
    state
        .computer
        .seen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// How a call ended without a result.
enum Failure {
    Action(ActionError),
    /// The user said no, or the card closed.
    Denied,
    Text(String),
    Refused(Refusal),
}

/// A browser refusal keeps the driver's shape: a result with `status: "refused"`.
struct Refusal {
    code: &'static str,
    message: String,
    detail: Option<Value>,
}

impl From<ActionError> for Failure {
    fn from(error: ActionError) -> Self {
        Self::Action(error)
    }
}

fn wrong(message: impl Into<String>) -> Failure {
    Failure::Text(message.into())
}

fn text_result(value: &Value) -> Value {
    json!({ "content": [{ "type": "text", "text": value.to_string() }] })
}

fn failed(mut result: Value) -> Value {
    result["isError"] = json!(true);
    result
}

impl Failure {
    /// The audited effect and code.
    fn outcome(&self) -> (&str, Option<&str>) {
        match self {
            Self::Action(error) => (error.effect, Some(&error.code)),
            Self::Denied => ("refused", Some("approval_denied")),
            Self::Text(_) => ("error", Some("computer_tool_error")),
            Self::Refused(refusal) => ("refused", Some(refusal.code)),
        }
    }

    fn result(self, browser: bool) -> Value {
        match self {
            Self::Action(error) => failed(text_result(&error.payload())),
            Self::Denied => {
                let what = if browser {
                    "Computer browser"
                } else {
                    "Computer"
                };
                let text = format!("{what} action was denied or cancelled; no input was sent.");
                failed(json!({ "content": [{ "type": "text", "text": text }] }))
            }
            Self::Text(text) => failed(json!({ "content": [{ "type": "text", "text": text }] })),
            Self::Refused(Refusal {
                code,
                message,
                detail,
            }) => {
                let mut refusal = json!({ "code": code, "message": message });
                if let Some(detail) = detail {
                    refusal["detail"] = detail;
                }
                json!({
                    "content": [{ "type": "text", "text": format!("refused ({code}): {message}") }],
                    "structuredContent": { "status": "refused", "refusal": refusal },
                })
            }
        }
    }
}

/// Whether the call changes something or shows what the user copied, so it is asked about and
/// written down.
fn needs_consent(name: &str, args: &Value) -> bool {
    let inspects = name == "computer_browser_dialog" && args["action"] == "inspect";
    !inspects && RULES[name]["annotations"]["readOnlyHint"] != true
}

/// Runs a computer tool and returns the whole MCP result, which can hold an image.
pub(super) async fn call(
    state: &AppState,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> Value {
    let Some(tool) = RULES.get(name) else {
        return Failure::Text(format!("Unknown Saint tool \"{name}\".")).result(false);
    };
    let mut args = args.clone();
    if let Some(args) = args.as_object_mut() {
        args.retain(|_, value| !value.is_null());
    }
    let browser = name.starts_with(BROWSER_PREFIX);
    if browser && !matches!(name, "computer_browser_state" | "computer_browser_prepare") {
        let target = args["target_id"].as_str().unwrap_or_default();
        if target.trim().is_empty() {
            let refusal = Refusal {
                code: "browser_target_required",
                message: TARGET_REQUIRED.to_string(),
                detail: None,
            };
            return Failure::Refused(refusal).result(true);
        }
    }
    if !fits(&args, &tool["inputSchema"]) {
        let message = format!(
            "Invalid arguments for {name}. Its input schema is {}.",
            tool["inputSchema"]
        );
        return Failure::Text(message).result(false);
    }
    let audited = needs_consent(name, &args);
    let outcome = if browser {
        browser_call(state, caller, name, &mut args).await
    } else {
        desktop_call(state, caller, name, &args).await
    };
    if audited {
        let (effect, code) = match &outcome {
            Ok(done) => (done.effect, done.code.as_deref()),
            Err(failure) => failure.outcome(),
        };
        state.computer.record(
            state,
            AuditEntry {
                tool: name,
                thread_id: &caller.thread_id,
                turn_id: caller.turn_id.as_deref(),
                args: &args,
                effect,
                code,
            },
        );
    }
    match outcome {
        Ok(done) => {
            state.computer.show_action(state, caller, name);
            done.result
        }
        Err(failure) => failure.result(browser),
    }
}

/// A finished call, with what is proven about its effect.
struct Done {
    result: Value,
    effect: &'static str,
    code: Option<String>,
}

impl Done {
    fn new(result: Value) -> Self {
        Self {
            result,
            effect: "dispatched-unknown",
            code: None,
        }
    }
}

async fn ask(
    state: &AppState,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> Result<(), Failure> {
    let real_input = input::is_real_input(OS, name, args);
    let answer = state
        .computer
        .authorize(state, caller, name, args, real_input)
        .await?;
    if answer != Answer::Accepted {
        return Err(Failure::Denied);
    }
    // The user may have taken minutes to answer.
    super::assert_caller_turn_active(state, caller)
        .map_err(|error| ActionError::not_sent(error.code, error.message).into())
}

// ── desktop ─────────────────────────────────────────────────────────────────

struct Desktop<'a> {
    computer: &'a Computer,
    caller: &'a GatewayCaller,
}

impl Desktop<'_> {
    /// Runs a driver tool; a refusal of the driver is an error here.
    async fn run(&self, name: &str, args: Value, mutation: bool) -> Result<Value, ActionError> {
        let observes = matches!(name, "get_window_state" | "get_desktop_state");
        let result = self
            .computer
            .run(self.caller, name, args, mutation, observes)
            .await?;
        let data = &result["structuredContent"];
        let refused = data["effect"] == "refused" || data["status"] == "refused";
        if result["isError"] != true && !refused {
            return Ok(result);
        }
        let texts = result["content"].as_array().into_iter().flatten();
        let texts: Vec<&str> = texts.filter_map(|part| part["text"].as_str()).collect();
        let first = |values: &[&Value]| {
            let mut values = values.iter().filter_map(|value| value.as_str());
            values.find(|value| !value.is_empty()).map(str::to_string)
        };
        let said = first(&[
            &data["message"],
            &data["refusal"]["message"],
            &data["reason"],
        ]);
        let message = Some(texts.join("\n")).filter(|text| !text.trim().is_empty());
        let not_sent = refused || data["effect"] == "not-dispatched" || !mutation;
        let code = first(&[&data["code"], &data["refusal"]["code"]]);
        Err(ActionError {
            code: match code.as_deref() {
                Some("desktop_input_paused") => "computer_input_paused",
                Some(code) => code,
                None if refused => "cua_refusal",
                None => "cua_action_failed",
            }
            .to_string(),
            effect: if not_sent {
                "not-dispatched"
            } else {
                "dispatched-unknown"
            },
            message: message
                .or(said)
                .map(|text| text.chars().take(2048).collect())
                .unwrap_or_else(|| "The native operation could not complete.".to_string()),
            wait_seconds: data["wait_seconds"].as_f64().map(|s| s.clamp(0.0, 60.0)),
        })
    }

    async fn read(&self, name: &str, args: Value) -> Result<Value, ActionError> {
        self.run(name, args, false).await
    }

    /// The windows, topmost first.
    async fn windows(&self) -> Result<Vec<Value>, ActionError> {
        let inventory = self.read("list_windows", json!({})).await?;
        let rows = inventory["structuredContent"]["windows"].as_array();
        let mut rows: Vec<&Value> = rows
            .ok_or_else(|| invalid("an invalid window list"))?
            .iter()
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row["z_index"].as_i64().unwrap_or(0)));
        let windows = rows.into_iter().filter_map(observation::window);
        Ok(windows
            .take(MAX_WINDOWS)
            .enumerate()
            .map(|(index, mut window)| {
                window["stackingIndex"] = json!(index);
                if let Some(window) = window.as_object_mut() {
                    window.remove("focused");
                }
                window
            })
            .collect())
    }

    async fn target(&self, window_id: &str) -> Result<Target, ActionError> {
        let windows = self.windows().await?;
        let window = windows.into_iter().find(|window| window["id"] == window_id);
        let native = window_id.rsplit(':').next().and_then(|id| id.parse().ok());
        match (window, native) {
            (Some(window), Some(native)) => Ok(Target { window, native }),
            _ => Err(ActionError::not_sent(
                "computer_window_not_found",
                format!("Window \"{window_id}\" is no longer listed: it closed, or its app is not answering, for example while it waits for a dialog the user has to close. List the windows again."),
            )),
        }
    }

    /// Reads one window, and makes sure the answer is about that window.
    async fn window_state(&self, target: &Target, mut args: Value) -> Result<Value, ActionError> {
        args["pid"] = target.window["pid"].clone();
        args["window_id"] = json!(target.native);
        let result = self.read("get_window_state", args).await?;
        let data = &result["structuredContent"];
        if data["pid"] != target.window["pid"] || data["window_id"] != target.native {
            return Err(invalid("an observation of a different window"));
        }
        Ok(result)
    }

    async fn controls(&self, target: &Target, pixels: bool) -> Result<Value, ActionError> {
        let args = json!({
            "include_screenshot": pixels,
            "max_dimension": MAX_IMAGE_SIDE,
            "include_accessibility_tree": true,
            "max_elements": 1024,
            "max_depth": 25,
        });
        self.window_state(target, args).await
    }

    fn memory(&self) -> std::sync::MutexGuard<'_, ComputerMemory> {
        self.computer.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keeps the size of a picture the agent gets.
    fn saw(&self, window_id: &str, picture: &Value) {
        let size = vec![picture["width"].clone(), picture["height"].clone()];
        let mut memory = self.memory();
        let thread = memory.thread(&self.caller.thread_id);
        remember(&mut thread.pictures, window_id, size);
    }

    fn seen_picture(&self, window_id: &str) -> Option<[f64; 2]> {
        let mut memory = self.memory();
        let pictures = &memory.thread(&self.caller.thread_id).pictures;
        let (_, size) = pictures.iter().find(|(id, _)| id == window_id)?;
        Some([size.first()?.as_f64()?, size.get(1)?.as_f64()?])
    }

    /// A picture for the agent.
    async fn picture(&self, target: &Target, side: u64) -> Result<(Value, Value), Failure> {
        let picture = self.capture(target, side).await?;
        self.saw(target.id().as_str().unwrap_or_default(), &picture.0);
        Ok(picture)
    }

    async fn capture(&self, target: &Target, side: u64) -> Result<(Value, Value), Failure> {
        let args = json!({
            "include_accessibility_tree": false,
            "include_screenshot": true,
            "max_dimension": side,
        });
        let result = self.window_state(target, args).await?;
        image_of(&result, target.window["id"].as_str())
    }
}

struct Target {
    window: Value,
    native: u64,
}

impl Target {
    fn id(&self) -> &Value {
        &self.window["id"]
    }
}

fn invalid(what: &str) -> ActionError {
    ActionError::not_sent(
        "invalid_response",
        format!("The desktop driver returned {what}."),
    )
}

/// The picture's description and its MCP block.
/// What works where one window cannot be captured.
const WHOLE_SCREEN: &str = "Read a window's text with computer_get_state({window_id}), or capture the whole screen with computer_get_state({include_screenshot:true}).";
const NO_CURSOR: &str = "This desktop does not tell where the pointer is. Nothing else needs it: act on a control by its ref, or take a place from computer_get_state({include_screenshot:true}).";
const NONE_LISTED: &str = "The desktop reported no windows. On Linux under Wayland an app shows here only when it offers accessibility; computer_get_state({include_screenshot:true}) may still capture the whole screen.";

fn image_of(result: &Value, window_id: Option<&str>) -> Result<(Value, Value), Failure> {
    let mut image = observation::screenshot(result, window_id).map_err(|_| {
        let reason = &result["structuredContent"]["screenshot_error"]["code"];
        if reason == "surface_identity_unproven" {
            return ActionError::not_sent(
                "window_capture_unsupported",
                format!("This Wayland desktop does not tell which pixels belong to one window. {WHOLE_SCREEN}"),
            );
        }
        ActionError::not_sent(
            "capture_unavailable",
            "The desktop driver returned no picture.",
        )
    })?;
    let data = image["bytesBase64"].take();
    if let Some(image) = image.as_object_mut() {
        image.remove("bytesBase64");
    }
    let block = json!({ "type": "image", "data": data, "mimeType": image["mimeType"] });
    Ok((image, block))
}

fn with_image(mut payload: Value, (image, block): (Value, Value)) -> Value {
    payload["screenshot"] = image;
    let mut result = text_result(&payload);
    if let Some(content) = result["content"].as_array_mut() {
        content.push(block);
    }
    result
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn desktop_call(
    state: &AppState,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> Result<Done, Failure> {
    if name == "computer_help" {
        return help(args).map(Done::new);
    }
    if needs_consent(name, args) {
        ask(state, caller, name, args).await?;
    }
    let desktop = Desktop {
        computer: &state.computer,
        caller,
    };
    let window_id = args["window_id"].as_str();
    let payload = match name {
        "computer_list_windows" => {
            let app = args["app"].as_str().map(str::to_lowercase);
            let mut windows = desktop.windows().await?;
            if windows.is_empty() {
                return Ok(Done::new(text_result(
                    &json!({ "windows": [], "note": NONE_LISTED }),
                )));
            }
            if let Some(app) = app {
                let is =
                    |value: &Value| value.as_str().map(str::to_lowercase).as_ref() == Some(&app);
                windows.retain(|window| is(&window["appName"]) || is(&window["title"]));
            }
            json!({ "windows": windows })
        }
        "computer_get_screen_size" => json!({ "screenSize": screen_size(&desktop).await? }),
        "computer_get_state" => return get_state(state, &desktop, args).await.map(Done::new),
        "computer_screenshot" => {
            let target = match window_id {
                Some(id) => desktop.target(id).await?,
                None => {
                    let windows = desktop.windows().await?;
                    let focused = windows.iter().find(|w| w["keyboardFocused"] == true);
                    let id = focused.and_then(|window| window["id"].as_str());
                    let id = id.ok_or_else(|| {
                        wrong(format!("No window is known to have the keyboard focus. Pass window_id from computer_list_windows. {WHOLE_SCREEN}"))
                    })?;
                    desktop.target(id).await?
                }
            };
            let side = args["max_dimension"].as_u64().unwrap_or(MAX_IMAGE_SIDE);
            let picture = desktop.picture(&target, side).await?;
            return Ok(Done::new(with_image(json!({}), picture)));
        }
        "computer_wait" => return wait(&desktop, args).await.map(Done::new),
        "computer_list_apps" => json!({ "apps": apps(&desktop).await? }),
        "computer_verify_state" => {
            let target = desktop.target(window_id.unwrap_or_default()).await?;
            let request = json!({
                "pid": target.window["pid"],
                "window_id": target.native,
                "expect": args["expect"],
            });
            let result = desktop.read("verify_state", request).await?;
            let data = &result["structuredContent"];
            let status = data["status"].as_str();
            let status = status.filter(|s| matches!(*s, "satisfied" | "unsatisfied"));
            json!({
                "status": status.unwrap_or("unknown"),
                "stable": data["stable"] == true,
                "samples": data["samples"].as_u64().unwrap_or(0),
                "elapsedMs": data["elapsed_ms"].as_u64().unwrap_or(0),
                "predicates": data["predicates"].as_array().cloned().unwrap_or_default(),
            })
        }
        "computer_zoom" => return zoom(&desktop, args).await.map(Done::new),
        "computer_get_cursor_position" => {
            let target = match window_id {
                Some(id) => Some(desktop.target(id).await?),
                None => None,
            };
            let result = desktop.read("get_cursor_position", json!({})).await?;
            let data = &result["structuredContent"];
            if data["available"] == false {
                return Err(ActionError::not_sent("cursor_position_unavailable", NO_CURSOR).into());
            }
            let (Some(x), Some(y)) = (data["x"].as_f64(), data["y"].as_f64()) else {
                return Err(invalid("no cursor position").into());
            };
            let mut position = json!({ "x": x, "y": y, "capturedAt": now() });
            if let Some(target) = target {
                let (left, top, width, height) = bounds(&target.window["bounds"]);
                position["windowId"] = target.id().clone();
                position["insideWindow"] =
                    json!(x >= left && x < left + width && y >= top && y < top + height);
            }
            position
        }
        "computer_launch_app" => return input::launch(&desktop, args).await,
        name if input::is_input_tool(name) => return input::act(&desktop, name, args).await,

        "computer_read_clipboard" => {
            let request = json!({ "include_text": true });
            let result = desktop.run("clipboard_read", request, true).await?;
            let text = result["structuredContent"]["text"].as_str();
            let text =
                text.ok_or_else(|| wrong("The clipboard does not contain readable text."))?;
            if text.chars().count() > MAX_CLIPBOARD_CHARS {
                return Err(wrong("Clipboard exceeds the tool's text limit."));
            }
            json!({ "value": text })
        }
        "computer_write_clipboard" => {
            let text = args["text"].as_str().unwrap_or_default();
            if text.chars().count() > MAX_CLIPBOARD_CHARS {
                return Err(wrong("The text exceeds the clipboard tool's limit."));
            }
            let request = json!({ "text": text });
            desktop.run("clipboard_write", request, true).await?;
            json!({ "written": true, "characters": text.chars().count() })
        }
        _ => return Err(wrong(format!("Unknown Saint tool \"{name}\"."))),
    };
    Ok(Done::new(text_result(&payload)))
}

fn bounds(rect: &Value) -> (f64, f64, f64, f64) {
    let side = |key: &str| rect[key].as_f64().unwrap_or(0.0);
    (side("x"), side("y"), side("width"), side("height"))
}

async fn screen_size(desktop: &Desktop<'_>) -> Result<Value, ActionError> {
    let result = desktop.read("get_screen_size", json!({})).await?;
    let data = &result["structuredContent"];
    let (Some(width), Some(height)) = (data["width"].as_f64(), data["height"].as_f64()) else {
        return Err(invalid("no screen size"));
    };
    let mut size = json!({ "width": width, "height": height });
    if let Some(scale) = data["scale_factor"].as_f64().filter(|scale| *scale > 0.0) {
        size["scale"] = json!(scale);
    }
    Ok(size)
}

/// The running apps. The driver lists every process on Linux, so one without a window or a
/// desktop entry is left out.
async fn apps(desktop: &Desktop<'_>) -> Result<Vec<Value>, ActionError> {
    let result = desktop.read("list_apps", json!({})).await?;
    let rows = result["structuredContent"]["apps"].as_array();
    let rows = rows.ok_or_else(|| invalid("an invalid app list"))?;
    let windows = desktop.windows().await?;
    let app = |row: &Value| {
        let pid = row["pid"].as_u64().filter(|pid| *pid > 0)?;
        let name = row["name"].as_str().or_else(|| row["app_name"].as_str());
        let name = name.filter(|name| !name.is_empty())?;
        let id = row["bundle_id"].as_str().filter(|id| !id.is_empty());
        let count = windows.iter().filter(|window| window["pid"] == pid).count();
        if count == 0 && id.is_none() {
            return None;
        }
        let mut app = json!({
            "pid": pid,
            "name": name.chars().take(256).collect::<String>(),
            "active": row["active"] == true || row["is_active"] == true,
            "windowCount": count,
        });
        if let Some(id) = id {
            app["bundleId"] = json!(id);
        }
        Some(app)
    };
    Ok(rows.iter().filter_map(app).take(1024).collect())
}

/// The controls and values an agent can read, without their place on the screen.
fn elements(data: &Value, filter: &str) -> Vec<Value> {
    let rows = data["elements"].as_array().into_iter().flatten();
    rows.filter_map(|row| {
        let text = |key: &str| row[key].as_str().map(str::trim).filter(|t| !t.is_empty());
        let label = text("label").or_else(|| text("title")).unwrap_or_default();
        let role = text("role").unwrap_or("Control");
        // A password is the user's to type, and not for the agent to see.
        let is_secret = |role: Option<&str>| role.is_some_and(|r| r.contains("SecureTextField"));
        let secret = is_secret(Some(role)) || is_secret(text("subrole"));
        let reference = match OS {
            Os::Linux => text("ref"),
            _ => text("element_token").filter(|_| !secret),
        };
        let is_field =
            OS != Os::Linux && matches!(role, "AXTextField" | "AXTextArea" | "AXComboBox" | "Edit");
        // A field without a name can still be filled.
        let editable = (row["editable"] == true || is_field) && reference.is_some();

        if label.is_empty() && text("value").is_none() && !editable {
            return None;
        }
        if !label.to_lowercase().contains(filter) {
            return None;
        }
        let mut element = json!({ "role": role, "label": label });
        for (key, value) in [
            ("value", text("value").filter(|_| !secret)),
            ("description", text("value_description")),
        ] {
            if let Some(value) = value.filter(|value| *value != label) {
                element[key] = json!(value.chars().take(2048).collect::<String>());
            }
        }
        if is_field && editable {
            element["editable"] = json!(true);
        }
        if let Some(reference) = reference {
            element["ref"] = json!(reference);
        }
        for key in ["enabled", "selected", "focused", "editable"] {
            if let Some(flag) = row[key].as_bool() {
                element[key] = json!(flag);
            }
        }
        Some(element)
    })
    .collect()
}

/// Added, removed and changed controls. Controls that share a role and label are told apart by
/// their order.
fn changes(before: Option<&[Value]>, after: &[Value]) -> Value {
    fn keyed(list: &[Value]) -> Vec<(String, &Value)> {
        let mut seen: HashMap<String, usize> = HashMap::new();
        list.iter()
            .map(|element| {
                let name = format!("{}\u{0}{}", element["role"], element["label"]);
                let count = seen.entry(name.clone()).or_default();
                *count += 1;
                (format!("{name}\u{0}{count}"), element)
            })
            .collect()
    }
    let (before, after) = (keyed(before.unwrap_or_default()), keyed(after));
    let known: HashMap<&str, &Value> = before.iter().map(|(k, e)| (k.as_str(), *e)).collect();
    let present: std::collections::HashSet<&str> = after.iter().map(|(k, _)| k.as_str()).collect();
    let (mut added, mut changed) = (Vec::new(), Vec::new());
    for (key, element) in &after {
        match known.get(key.as_str()) {
            None => added.push(*element),
            Some(old) if old != element => changed.push(*element),
            Some(_) => {}
        }
    }
    let removed = before
        .iter()
        .filter(|(key, _)| !present.contains(key.as_str()));
    let removed: Vec<&Value> = removed.map(|(_, element)| *element).collect();
    json!({ "added": added, "removed": removed, "changed": changed })
}

async fn get_state(
    state: &AppState,
    desktop: &Desktop<'_>,
    args: &Value,
) -> Result<Value, Failure> {
    let pixels = args["include_screenshot"] == true;
    let Some(window_id) = args["window_id"].as_str() else {
        let mut payload = json!({
            "windows": desktop.windows().await?,
            "screenSize": screen_size(desktop).await?,
            "capturedAt": now(),
            "note": "Pass window_id to read a window's controls.",
        });
        if !pixels {
            return Ok(text_result(&payload));
        }
        let result = desktop.read("get_desktop_state", json!({})).await?;
        payload["screenshotScope"] = json!("primary display");
        return Ok(with_image(payload, image_of(&result, None)?));
    };
    let target = desktop.target(window_id).await?;
    let result = desktop.controls(&target, pixels).await?;
    let data = &result["structuredContent"];
    let filter = args["label_contains"]
        .as_str()
        .unwrap_or_default()
        .to_lowercase();
    let mut found = elements(data, &filter);
    let omitted = found.len().saturating_sub(MAX_ELEMENTS);
    found.truncate(MAX_ELEMENTS);
    let mut payload = json!({ "windows": [target.window], "capturedAt": now() });
    if data["elements_complete"] != true {
        payload["elementsSourceIncomplete"] = json!(true);
    }
    if omitted > 0 {
        payload["elementsTruncated"] = json!(true);
        payload["elementsOmitted"] = json!(omitted);
    }
    if args["include_text"] == true {
        let lines = found.iter().map(|element| {
            let part = |key: &str| element[key].as_str().unwrap_or_default().to_string();
            format!("{} {} {}", part("role"), part("label"), part("value"))
                .trim_end()
                .to_string()
        });
        payload["text"] = json!(lines.collect::<Vec<_>>().join("\n"));
    }
    let before = {
        let mut memory = memory(state);
        let thread = memory.thread(&desktop.caller.thread_id);
        let scope = format!("{window_id}\u{0}{filter}");
        remember(&mut thread.elements, &scope, found.clone())
    };
    if args["diff"] == true {
        payload["elementChanges"] = changes(before.as_deref(), &found);
    } else {
        payload["elements"] = json!(found);
    }
    if !pixels {
        return Ok(text_result(&payload));
    }
    let picture = image_of(&result, Some(window_id))?;
    desktop.saw(window_id, &picture.0);
    Ok(with_image(payload, picture))
}

async fn wait(desktop: &Desktop<'_>, args: &Value) -> Result<Value, Failure> {
    let limit = Duration::from_millis(args["duration_ms"].as_u64().unwrap_or(0).min(MAX_WAIT_MS));
    let (label, settle) = (args["label"].as_str(), args["settle"] == true);
    let started = Instant::now();
    let waited = || started.elapsed().as_millis() as u64;
    if label.is_none() && !settle {
        tokio::time::sleep(limit).await;
        return Ok(text_result(&json!({ "waitedMs": waited() })));
    }
    if label.is_some() && settle {
        return Err(wrong(
            "A settle wait cannot combine with label; pick one observation mode.",
        ));
    }
    let window_id = args["window_id"].as_str();
    let window_id = window_id.ok_or_else(|| wrong("This wait requires window_id."))?;
    let target = desktop.target(window_id).await?;
    let Some(label) = label else {
        let (mut seen, mut since) = (None, Instant::now());
        let settled = loop {
            let result = desktop.controls(&target, false).await?;
            let now = elements(&result["structuredContent"], "");
            if now.is_empty() {
                return Err(ActionError::not_sent("accessibility_unavailable", NO_CONTROLS).into());
            }
            if seen.as_ref() != Some(&now) {
                (seen, since) = (Some(now), Instant::now());
            } else if since.elapsed() >= QUIET {
                break true;
            }
            if started.elapsed() >= limit {
                break false;
            }
            tokio::time::sleep(POLL).await;
        };
        let payload = json!({ "settled": settled, "waitedMs": waited() });
        return Ok(text_result(&payload));
    };
    let label = label.trim();
    if label.is_empty() {
        return Err(wrong(
            "A conditional wait requires a nonempty label and window_id.",
        ));
    }
    let role = args["role"].as_str();
    let status = loop {
        let result = match desktop.controls(&target, false).await {
            Ok(result) => result,
            Err(error) => match desktop.target(window_id).await {
                Err(gone) if gone.code == "computer_window_not_found" => break "closed",
                _ => return Err(error.into()),
            },
        };
        let data = &result["structuredContent"];
        let found = elements(data, "").into_iter().filter(|element| {
            element["label"]
                .as_str()
                .is_some_and(|l| l.eq_ignore_ascii_case(label))
                && role.map_or(true, |role| {
                    element["role"]
                        .as_str()
                        .is_some_and(|r| r.eq_ignore_ascii_case(role))
                })
        });
        match found.count() {
            1 => break "ready",
            0 if elements(data, "").is_empty() => break "unavailable",
            0 if started.elapsed() >= limit => break "timeout",
            0 => tokio::time::sleep(POLL).await,
            _ => break "ambiguous",
        }
    };
    let payload = json!({ "status": status, "waitedMs": waited() });
    if status == "closed" || args["include_screenshot"] == false {
        return Ok(text_result(&payload));
    }
    let picture = desktop.picture(&target, MAX_IMAGE_SIDE).await?;
    Ok(with_image(payload, picture))
}

async fn zoom(desktop: &Desktop<'_>, args: &Value) -> Result<Value, Failure> {
    let target = desktop
        .target(args["window_id"].as_str().unwrap_or_default())
        .await?;
    let (x, y, width, height) = bounds(args);
    let (_, _, window_width, window_height) = bounds(&target.window["bounds"]);
    if width <= 0.0 || height <= 0.0 {
        return Err(wrong(
            "The zoom region needs finite geometry and positive size.",
        ));
    }
    if x < 0.0 || y < 0.0 || x + width > window_width || y + height > window_height {
        let message = format!(
            "The zoom region must lie inside the window, which is {window_width}x{window_height}."
        );
        return Err(ActionError::not_sent("invalid_geometry", message).into());
    }
    // The driver wants pixels of the picture it took last.
    let request = json!({ "include_accessibility_tree": false, "include_screenshot": true });
    let state = desktop.window_state(&target, request).await?;
    let (picture, _) = image_of(&state, None)?;
    let scale = state["structuredContent"]["screenshot_scale"].as_f64();
    let scale = scale.filter(|scale| *scale > 0.0);
    let scale = scale.unwrap_or(picture["width"].as_f64().unwrap_or(0.0) / window_width);
    let request = json!({
        "pid": target.window["pid"],
        "window_id": target.native,
        "x1": x * scale,
        "y1": y * scale,
        "x2": (x + width) * scale,
        "y2": (y + height) * scale,
    });
    let result = desktop.read("zoom", request).await?;
    let mut content = result["content"].as_array().into_iter().flatten();
    let image = content.find(|part| part["type"] == "image" && part["data"].is_string());
    let Some(image) = image else {
        return Err(ActionError::not_sent(
            "capture_unavailable",
            "The driver returned no zoom image.",
        )
        .into());
    };
    let block = json!({ "type": "image", "data": image["data"], "mimeType": image["mimeType"] });
    let picture = json!({
        "windowId": target.id(),
        "width": result["structuredContent"]["width"],
        "height": result["structuredContent"]["height"],
        "capturedAt": now(),
    });
    Ok(with_image(json!({}), (picture, block)))
}

fn help(args: &Value) -> Result<Value, Failure> {
    let text = match (args["tool"].as_str(), args["topic"].as_str()) {
        (Some(_), Some(_)) => return Err(wrong("Pass topic or tool, not both.")),
        (Some(tool), None) => {
            let tool = RULES
                .get(tool)
                .ok_or_else(|| wrong(format!("There is no computer tool named \"{tool}\".")))?;
            json!({ "name": tool["name"], "description": tool["description"], "inputSchema": tool["inputSchema"] })
                .to_string()
        }
        (None, Some(topic)) => {
            let chapters = CHAPTERS
                .iter()
                .filter(|(name, ..)| topic == "all" || *name == topic);
            let chapters: Vec<String> = chapters
                .map(|(name, _, text)| format!("## {name}\n{text}"))
                .collect();
            chapters.join("\n\n")
        }
        (None, None) => {
            let lines = CHAPTERS
                .iter()
                .map(|(name, line, _)| format!("{name} — {line}"));
            lines.collect::<Vec<_>>().join("\n")
        }
    };
    Ok(json!({ "content": [{ "type": "text", "text": text }] }))
}

// ── browser ─────────────────────────────────────────────────────────────────

const TARGET_REQUIRED: &str = "Browser actions require the target_id returned by a successful computer_browser_state bind; pid and native window_id are not browser target capabilities. Bind once using computer_browser_state, then use its target_id and tab_id. If the bind was refused, these actions cannot control that browser: report the limitation. No browser was launched or changed.";
const EXISTING_PROFILE: &str = "This Computer route cannot attach to your existing browser profile. If a separate browser without your cookies satisfies the task, call computer_browser_prepare({allow_launch:true,profile:{mode:\"isolated_new\"}}). Use isolated_named with a task-specific name if the profile must survive browser restarts. Do not substitute it when the task requires your existing profile.";
const DIALOG_STAYS: &str = "This browser cannot answer a page's own dialog here, and the page waits until it is gone. Open the page again with computer_browser_navigate, which closes the dialog without an answer. If the task needs the answer, tell the user.";
const NO_WINDOWS: &str = "Showing a browser window is not available here. Keep windowed false to work in the background.";
const PID_ONLY_BIND: &str = "A pid-only bind is for a live driver-owned headless browser. An existing desktop browser needs a native-window bind with computer_browser_state({pid,window_id}) and a verified CDP endpoint. Only a successful bind returns target_id for computer_browser_navigate and other browser actions. If that bind is unavailable, report it; do not send pid/window_id to browser actions or silently replace the user's profile.";
const FIELD_MATCHED: &str = "Field value matched; application effect unverified. Observe once; do not repeat the input automatically.";

fn driver_name(name: &str) -> &'static str {
    match name {
        "computer_browser_state" => "get_browser_state",
        "computer_browser_prepare" => "browser_prepare",
        "computer_browser_navigate" => "browser_navigate",
        "computer_browser_click" => "browser_click",
        "computer_browser_dialog" => "browser_dialog",
        "computer_browser_upload" => "browser_set_input_files",
        "computer_browser_download" => "browser_download",
        "computer_browser_pointer" => "browser_pointer",
        // Pressing Enter is typing a line end.
        _ => "browser_type",
    }
}

async fn browser_call(
    state: &AppState,
    caller: &GatewayCaller,
    name: &str,
    args: &mut Value,
) -> Result<Done, Failure> {
    if let Some(tab) = omitted_tab(state, caller, args).map_err(Failure::Refused)? {
        args["tab_id"] = tab;
    }
    if name == "computer_browser_press" {
        args["mode"] = json!("keystrokes");
        args["text"] = json!("\n");
    }
    let narrows = ["scope_ref", "query", "continuation"]
        .iter()
        .any(|key| args.get(key).is_some());
    if name == "computer_browser_state" && narrows && args.get("snapshot_format").is_none() {
        // The driver's default snapshot refuses all three.
        args["snapshot_format"] = json!("semantic_v2");
    }
    if args["windowed"] == true {
        return Err(ActionError::not_sent("foreground_not_requested", NO_WINDOWS).into());
    }
    let changes = needs_consent(name, args);
    if changes {
        ask(state, caller, name, args).await?;
    }
    let request = with_workspace_paths(state, caller, name, args)?;
    let profile = named_profile(name, args);
    if let Some(done) = open_profile(state, caller, profile).await {
        return Ok(done);
    }
    let observes = name == "computer_browser_state";
    let result = state
        .computer
        .run(
            caller,
            driver_name(name),
            request.clone(),
            changes,
            observes,
        )
        .await?;
    remember_tabs(state, caller, &result["structuredContent"]);
    let pid = &result["structuredContent"]["prepared_pid"];
    if let Some(profile) = profile.filter(|_| pid.is_u64()) {
        let mut memory = memory(state);
        let thread = memory.thread(&caller.thread_id);
        remember(&mut thread.profiles, profile, vec![pid.clone()]);
    }
    let (effect, code) = proven_effect(name, &request, &result);
    Ok(Done {
        result: mcp_result(explain(name, args, result)),
        effect,
        code,
    })
}

/// The named profile a call wants to launch.
fn named_profile<'a>(name: &str, args: &'a Value) -> Option<&'a str> {
    let launches = name == "computer_browser_prepare" && args.get("pid").is_none();
    let profile = &args["profile"];
    let named = launches && profile["mode"] == "isolated_named";
    profile["name"].as_str().filter(|_| named)
}

/// A browser stays open between turns, and the driver refuses to launch its profile again. So
/// a thread that asks for a profile it has open gets that browser.
async fn open_profile(
    state: &AppState,
    caller: &GatewayCaller,
    profile: Option<&str>,
) -> Option<Done> {
    let pid = {
        let mut memory = memory(state);
        let known = &memory.thread(&caller.thread_id).profiles;
        let known = known
            .iter()
            .find(|(name, _)| Some(name.as_str()) == profile)?;
        known.1.first()?.clone()
    };
    let name = "computer_browser_prepare";
    let args = json!({ "pid": pid, "allow_launch": false });
    let result = state
        .computer
        .run(caller, driver_name(name), args.clone(), true, false)
        .await
        .ok()?;
    let found = result["isError"] != true && result["structuredContent"]["prepared_pid"] == pid;
    // Closed since: the caller launches it again.
    found.then(|| Done::new(mcp_result(explain(name, &args, result))))
}

fn tabs_of(structured: &Value) -> Vec<Value> {
    let tabs = structured["tabs"].as_array().into_iter().flatten();
    tabs.filter(|tab| tab["tab_id"].as_str().is_some_and(|id| !id.is_empty()))
        .take(100)
        .map(|tab| {
            let mut kept = Map::new();
            for key in ["tab_id", "active", "title", "url"] {
                if let Some(value) = tab.get(key).filter(|value| !value.is_null()) {
                    kept.insert(key.to_string(), value.clone());
                }
            }
            Value::Object(kept)
        })
        .collect()
}

fn remember_tabs(state: &AppState, caller: &GatewayCaller, structured: &Value) {
    let tabs = tabs_of(structured);
    if let Some(target) = structured["target_id"]
        .as_str()
        .filter(|_| !tabs.is_empty())
    {
        let mut memory = memory(state);
        remember(&mut memory.thread(&caller.thread_id).targets, target, tabs);
    }
}

/// The only tab, or the only active one.
pub(crate) fn obvious_tab(tabs: &[Value]) -> Option<&Value> {
    if let [tab] = tabs {
        return Some(&tab["tab_id"]);
    }
    let mut active = tabs.iter().filter(|tab| tab["active"] == true);
    let first = active.next()?;
    active.next().is_none().then_some(&first["tab_id"])
}

fn describe_tabs(tabs: &[Value]) -> String {
    let listed = tabs.iter().take(LISTED_TABS).map(|tab| {
        let active = if tab["active"] == true {
            " (active)"
        } else {
            ""
        };
        format!("{}{active}", tab["tab_id"])
    });
    let listed = listed.collect::<Vec<_>>().join(", ");
    match tabs.len().saturating_sub(LISTED_TABS) {
        0 => listed,
        more => format!("{listed} and {more} more"),
    }
}

/// The tab a call left out, from what this thread bound before.
fn omitted_tab(
    state: &AppState,
    caller: &GatewayCaller,
    args: &Value,
) -> Result<Option<Value>, Refusal> {
    let given = |key: &str| args[key].as_str().filter(|id| !id.is_empty());
    let Some(target) = given("target_id").filter(|_| given("tab_id").is_none()) else {
        return Ok(None);
    };
    if args.get("pid").is_some() || args.get("window_id").is_some() {
        return Ok(None);
    }
    let tabs = {
        let mut memory = memory(state);
        let known = &memory.thread(&caller.thread_id).targets;
        let known = known.iter().find(|(id, _)| id == target);
        known.map(|(_, tabs)| tabs.clone()).unwrap_or_default()
    };
    if let Some(tab) = obvious_tab(&tabs) {
        return Ok(Some(tab.clone()));
    }
    let code = "browser_tab_required";
    if tabs.is_empty() {
        return Err(Refusal {
            code,
            message: format!("no tab_id was given and this thread has no bind result for target \"{target}\" to resolve one from. Bind the browser first with computer_browser_state (pid alone for a driver-owned headless browser; pid + window_id for a native window); its result lists every tab's tab_id."),
            detail: None,
        });
    }
    Err(Refusal {
        code,
        message: format!("no tab_id was given and target \"{target}\" has {} tabs with no single active tab to default to. Pass the tab_id you want: {}.", tabs.len(), describe_tabs(&tabs)),
        detail: Some(json!({ "tabs": tabs })),
    })
}

/// File paths are resolved here, so a link cannot lead a transfer out of the workspace.
fn with_workspace_paths(
    state: &AppState,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> Result<Value, Failure> {
    let key = match name {
        "computer_browser_upload" => "files",
        "computer_browser_download" => "destination_root",
        _ => return Ok(args.clone()),
    };
    let root = workspace_of(state, caller).and_then(|root| Path::new(&root).canonicalize().ok());
    let root = root.ok_or_else(|| {
        wrong("No canonical workspace is available for browser file transfer; the call was refused before it ran.")
    })?;
    let inside = |raw: &Value| -> Result<PathBuf, Failure> {
        let path = raw
            .as_str()
            .map(Path::new)
            .filter(|path| path.is_absolute());
        let path = path.ok_or_else(|| wrong(format!("\"{key}\" must be an absolute path.")))?;
        let real = path
            .canonicalize()
            .map_err(|_| wrong(format!("\"{key}\" does not resolve to an existing path.")))?;
        if !real.starts_with(&root) {
            return Err(wrong(format!(
                "\"{key}\" resolves outside the active workspace."
            )));
        }
        Ok(real)
    };
    let mut args = args.clone();
    args[key] = match args[key].as_array() {
        Some(files) => {
            let files: Result<Vec<PathBuf>, Failure> = files.iter().map(inside).collect();
            json!(files?)
        }
        None => json!(inside(&args[key])?),
    };
    Ok(args)
}

/// What the driver's own evidence proves. That input was sent, or that a page changed, is not
/// proof of what the page made of it.
fn proven_effect(name: &str, args: &Value, result: &Value) -> (&'static str, Option<String>) {
    let data = &result["structuredContent"];
    let refusal = &data["refusal"];
    let delivered = refusal["detail"]["delivered_chars"].as_f64().unwrap_or(0.0) > 0.0;
    if data["effect"] == "partial" || (refusal["code"] == "browser_input_incomplete" && delivered) {
        return ("dispatched-unknown", None);
    }
    let code = |values: &[&Value], other: &str| {
        let mut values = values.iter().filter_map(|value| value.as_str());
        Some(values.next().unwrap_or(other).to_string())
    };
    if data["status"] == "refused" || data["effect"] == "refused" {
        let code = code(&[&refusal["code"], &data["code"]], "browser_refused");
        return ("refused", code);
    }
    if result["isError"] == true {
        return ("error", code(&[&data["error"]], "browser_error"));
    }
    let saved = name == "computer_browser_download"
        && data["status"] == "completed"
        && data["download_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
        && data["bytes"].is_u64();
    let same = |key: &str| args[key].is_string() && data[key] == args[key];
    let check = &data["verification"];
    let arrived = name == "computer_browser_navigate"
        && data["status"] == "ok"
        && ["target_id", "tab_id", "url"].into_iter().all(same)
        && check["scope"] == "navigation"
        && check["method"] == "page_frame_tree"
        && check["status"] == "confirmed";
    let effect = if saved || arrived {
        "verified"
    } else {
        "dispatched-unknown"
    };
    (effect, None)
}

fn field_matched(name: &str, args: &Value, result: &Value) -> bool {
    let data = &result["structuredContent"];
    let evidence = data["evidence"].as_array();
    name == "computer_browser_type"
        && args.get("mode").map_or(true, |mode| mode == "insert_text")
        && args["replace"] == true
        && args["input_route"] == "dom_event"
        && result["isError"] != true
        && data["effect"] == "unverifiable"
        && data["route"] == "dom"
        && evidence.is_some_and(|list| list.iter().any(|item| item["kind"] == "value_readback"))
}

fn append_line(result: &mut Value, line: &str) {
    let content = result["content"].as_array_mut();
    let text = content.and_then(|parts| parts.iter_mut().find(|part| part["text"].is_string()));
    match text {
        Some(part) => {
            let text = part["text"].as_str().unwrap_or_default();
            part["text"] = json!(format!("{text}\n{line}"));
        }
        None => {
            let mut parts = result["content"].as_array().cloned().unwrap_or_default();
            parts.push(json!({ "type": "text", "text": line }));
            result["content"] = json!(parts);
        }
    }
}

/// Adds what the agent needs for its next call, and says what a refusal means here.
fn explain(name: &str, args: &Value, mut result: Value) -> Value {
    if field_matched(name, args, &result) {
        let mut content = vec![json!({ "type": "text", "text": FIELD_MATCHED })];
        let parts = result["content"].as_array().into_iter().flatten();
        content.extend(parts.filter(|part| part["type"] != "text").cloned());
        result["content"] = json!(content);
        return result;
    }
    let data = result["structuredContent"].clone();
    // The driver sums up a refused action without its cause, which only its text names.
    if data["effect"] == "refused" && data["message"].is_null() {
        let parts = result["content"].as_array().into_iter().flatten();
        let why = parts.filter_map(|part| part["text"].as_str()).next();
        if let Some(why) = why.map(str::to_string) {
            result["structuredContent"]["message"] = json!(why);
        }
    }
    if data["status"] == "refused" && data["refusal"].is_object() {
        let code = data["refusal"]["code"]
            .as_str()
            .unwrap_or("browser_refused");
        let (tab, target) = (args["tab_id"].as_str(), args["target_id"].as_str());
        let message = match code {
            "browser_consent_required" if name == "computer_browser_prepare" => {
                EXISTING_PROFILE.to_string()
            }
            "browser_wrong_target_refused"
                if name == "computer_browser_state"
                    && args.get("pid").is_some()
                    && args.get("window_id").is_none() =>
            {
                PID_ONLY_BIND.to_string()
            }
            // The driver names a mode that Computer never allows.
            "browser_input_trust_unavailable" if name == "computer_browser_dialog" => {
                DIALOG_STAYS.to_string()
            }
            "browser_tab_not_found"
                if tab.is_some_and(|tab| Some(tab) == target || tab.starts_with("bt-")) =>
            {
                let tab = tab.unwrap_or_default();
                let target = target.map_or("that call".to_string(), |id| format!("\"{id}\""));
                format!("tab_id \"{tab}\" is a target id, not a tab id, so it names no tab of target {target}. target_id identifies the bound browser; each tab carries its own tab_id (tab-…) in the bind result's tabs list. Pass that tab_id here.")
            }
            _ => return result,
        };
        let text = format!("refused ({code}): {message}");
        result["content"] = json!([{ "type": "text", "text": text }]);
        result["structuredContent"]["refusal"]["message"] = json!(message);
        return result;
    }
    let Some(target) = data["target_id"].as_str() else {
        if let (Some(pid), "computer_browser_prepare") = (data["prepared_pid"].as_u64(), name) {
            append_line(&mut result, &format!("ids: prepared_pid={pid} (a bind key, not a target or tab id); next: computer_browser_state {{pid: {pid}}} — a driver-owned headless bind takes pid alone (window_id only for a native browser window); the bind result names target_id and each tab's tab_id."));
        }
        return result;
    };
    let tabs = tabs_of(&data);
    let obvious = obvious_tab(&tabs).and_then(Value::as_str);
    let line = match data["tab_id"].as_str().or(obvious) {
        Some(tab) => {
            result["structuredContent"]["tab_id"] = json!(tab);
            let active = if obvious == Some(tab) {
                " (active)"
            } else {
                ""
            };
            format!("ids: target_id={target}; tab_id={tab}{active}")
        }
        None if tabs.is_empty() => format!("ids: target_id={target}"),
        None => format!("ids: target_id={target}; tabs: {}", describe_tabs(&tabs)),
    };
    append_line(&mut result, &line);
    result
}

fn mcp_result(result: Value) -> Value {
    let parts = result["content"].as_array().into_iter().flatten();
    let content = parts.filter_map(|part| {
        let text = |key: &str| part[key].as_str();
        match part["type"].as_str()? {
            "text" => Some(json!({ "type": "text", "text": text("text")? })),
            "image" => Some(
                json!({ "type": "image", "data": text("data")?, "mimeType": text("mimeType")? }),
            ),
            _ => None,
        }
    });
    let mut content: Vec<Value> = content.collect();
    let data = &result["structuredContent"];
    if content.is_empty() {
        let shown = if data.is_object() {
            data.to_string()
        } else {
            r#"{"status":"ok"}"#.to_string()
        };
        content.push(json!({ "type": "text", "text": shown }));
    }
    let mut mcp = json!({ "content": content });
    if data.is_object() {
        mcp["structuredContent"] = data.clone();
    }
    if result["isError"] == true {
        mcp["isError"] = json!(true);
    }
    mcp
}

#[cfg(test)]
#[path = "computer_tools_tests.rs"]
mod tests;
