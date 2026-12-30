// FILE: cua_host/linux_access.rs
// Purpose: Reads the windows and controls of Linux apps, presses a control and fills a field,
//          all through the desktop's accessibility service (AT-SPI).
// Layer: Desktop Computer-Use host.
//
// An app does these actions itself: the pointer does not move, the keyboard focus stays where
// the person has it, and no key or button can stay held down when an agent is stopped. It works
// the same under Wayland and X11.
//
// A target is named by an opaque reference, looked up again and compared right before the press,
// and never replaced by a click at a coordinate. The idea comes from Opensky
// (github.com/saadkamal/opensky); none of its code is used here.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Type};
use zbus::Connection;

use super::admission::Refusal;

const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const ACTION: &str = "org.a11y.atspi.Action";
const COMPONENT: &str = "org.a11y.atspi.Component";
const EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";
const TEXT: &str = "org.a11y.atspi.Text";
const VALUE: &str = "org.a11y.atspi.Value";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// One question to an app. An app that hangs must not hang the others.
const ANSWER_TIMEOUT: Duration = Duration::from_millis(800);
/// A press can open a dialog before the app answers.
const ACTION_TIMEOUT: Duration = Duration::from_secs(3);
const READ_BUDGET: Duration = Duration::from_secs(8);
const EFFECT_WAIT: Duration = Duration::from_millis(500);
const EFFECT_POLL: Duration = Duration::from_millis(50);
const MAX_APPS: usize = 256;
const MAX_CHILDREN: usize = 400;
const MAX_VISITED: usize = 6_000;
const MAX_TEXT: i32 = 2_048;
const MAX_VALUE_CHARS: usize = 100_000;
const REMEMBERED_WINDOWS: usize = 64;
const REMEMBERED_NAMES: usize = 1_024;

mod state {
    pub const ACTIVE: u64 = 1 << 1;
    pub const CHECKED: u64 = 1 << 4;
    pub const DEFUNCT: u64 = 1 << 6;
    pub const EDITABLE: u64 = 1 << 7;
    pub const ENABLED: u64 = 1 << 8;
    pub const FOCUSED: u64 = 1 << 12;
    pub const MODAL: u64 = 1 << 16;
    pub const SELECTABLE: u64 = 1 << 22;
    pub const SELECTED: u64 = 1 << 23;
    pub const SENSITIVE: u64 = 1 << 24;
    pub const SHOWING: u64 = 1 << 25;
    pub const VISIBLE: u64 = 1 << 30;
    pub const CHECKABLE: u64 = 1 << 41;
    pub const READ_ONLY: u64 = 1 << 43;
}

/// ATSPI_ROLE_PASSWORD_TEXT. Qt names such a field "text", so only the number is reliable.
const PASSWORD_ROLE_NUMBER: u32 = 40;
const PASSWORD_ROLE: &str = "password text";
/// ATSPI_ROLE_TERMINAL, also inside editors and file managers.
const TERMINAL_ROLE_NUMBER: u32 = 60;
const CHECK_ROLES: &[&str] = &[
    "check box",
    "check menu item",
    "radio button",
    "radio menu item",
    "toggle button",
    "switch",
];
/// What apps call the action that stands for a click, best first.
const PRESSES: &[&str] = &[
    "click",
    "press",
    "toggle",
    "activate",
    "jump",
    "open",
    "dodefault",
    "do default",
    "showmenu",
    "show menu",
    "popup",
];
/// Windows that ask the person for a password or a permission.
const PROTECTED: &[&str] = &[
    "polkit",
    "pinentry",
    "xdg-desktop-portal",
    "kwallet",
    "ksecretd",
    "gcr-prompter",
    "gnome-keyring",
    "ksshaskpass",
    "ssh-askpass",
    "kscreenlocker",
    "gnome-screensaver",
];

/// Programs that run what is typed into them. More of them are known by the role of the control.
const TERMINALS: &[&str] = &[
    "alacritty",
    "blackbox",
    "cool-retro-term",
    "deepin-terminal",
    "foot",
    "footclient",
    "ghostty",
    "gnome-terminal",
    "gnome-terminal-server",
    "guake",
    "kgx",
    "kitty",
    "konsole",
    "krunner",
    "lxterminal",
    "mate-terminal",
    "ptyxis",
    "qterminal",
    "rio",
    "rxvt",
    "st",
    "terminator",
    "terminology",
    "tilda",
    "tilix",
    "urxvt",
    "warp",
    "wezterm",
    "wezterm-gui",
    "xfce4-terminal",
    "xterm",
    "yakuake",
];

/// An object of an app: its connection on the accessibility bus and its path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Object {
    owner: String,
    path: String,
}

impl Object {
    fn root(owner: &str) -> Self {
        Self {
            owner: owner.to_string(),
            path: ROOT.to_string(),
        }
    }
}

struct Window {
    object: Object,
    /// The driver's number for it at this moment.
    listed_id: u64,
    pid: u32,
    app: String,
    title: String,
    states: u64,
}

/// What an app said about one of its controls.
struct Control {
    object: Object,
    role: String,
    label: String,
    states: u64,
    interfaces: Vec<String>,
}

impl Control {
    fn has(&self, interface: &str) -> bool {
        self.interfaces.iter().any(|name| name == interface)
    }

    fn enabled(&self) -> bool {
        // GTK 4 says only "sensitive".
        self.states & (state::ENABLED | state::SENSITIVE) != 0
    }

    fn accepts_text(&self) -> bool {
        self.role != PASSWORD_ROLE
            && self.states & state::EDITABLE != 0
            && self.states & state::READ_ONLY == 0
            && self.has(EDITABLE_TEXT)
    }

    fn selected(&self) -> Option<bool> {
        if self.states & state::CHECKABLE != 0 || CHECK_ROLES.contains(&self.role.as_str()) {
            return Some(self.states & state::CHECKED != 0);
        }
        (self.states & state::SELECTABLE != 0).then_some(self.states & state::SELECTED != 0)
    }

    /// Names this object for as long as it keeps its role and label. A button that became
    /// another button gets another name, so an old reference no longer finds it.
    fn reference(&self, window: &Object) -> String {
        let mut hash = Sha256::new();
        for part in [
            &window.owner,
            &window.path,
            &self.object.path,
            &self.role,
            &self.label,
        ] {
            hash.update(part.as_bytes());
            hash.update([0]);
        }
        let digest = hash.finalize();
        digest[..8].iter().map(|b| format!("{b:02x}")).collect()
    }
}

pub(super) enum Problem {
    /// Nothing was sent.
    Refused(Refusal),
    /// The app did not answer after the action was sent.
    Unknown(String),
}

impl From<Refusal> for Problem {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

fn unavailable(detail: impl std::fmt::Display) -> Refusal {
    Refusal::new(
        "accessibility_unavailable",
        &format!("The desktop's accessibility service did not answer: {detail}"),
    )
}

fn gone() -> Refusal {
    Refusal::new(
        "computer_window_not_found",
        "The accessibility service no longer lists this window. List the windows again.",
    )
}

/// Some apps wait for a dialog inside their own click handler and answer nobody until then.
fn not_answering() -> Refusal {
    Refusal::new(
        "app_not_answering",
        "This app is not answering. It may be busy, or waiting for a dialog it opened that only the user can close. Ask the user to look at it. Nothing was sent.",
    )
}

fn stale() -> Refusal {
    Refusal::new(
        "stale_ref",
        "This ref no longer names a control of that window. Read the window again with computer_get_state and use a ref from that answer. Nothing was sent.",
    )
}

/// Where typed text goes.
pub(super) struct Keyboard {
    window: Object,
    field: Option<Object>,
}

/// An action that was checked and can be sent.
pub(super) struct Prepared {
    control: Control,
    step: Step,
}

enum Step {
    Press(i32),
    Fill(String),
    Number(f64),
}

#[derive(Default)]
pub(super) struct Accessibility {
    bus: tokio::sync::Mutex<Option<Connection>>,
    /// The controls last read in each window, by reference; the oldest window first.
    seen: Mutex<VecDeque<(Object, HashMap<String, Object>)>>,
    /// The titles of the windows the driver listed with numbers of the display server.
    titles: Mutex<HashMap<(u32, u64), String>>,
    /// The windows listed from the accessibility service, by the number an agent was given. The
    /// driver counts them anew each time, so its number moves on when a dialog opens; this one
    /// stays with its window.
    names: Mutex<HashMap<(u32, u64), Object>>,
}

/// Where a compositor does not list its windows, the driver takes them from the accessibility
/// service and names each by its process and its place among the windows of that process. The
/// same number here keeps the driver's own tools usable on it.
fn listed_id(pid: u32, index: usize) -> Option<u64> {
    (index <= 0xffff).then(|| (u64::from(pid) << 16) | index as u64)
}

/// Whether the driver's list came from the accessibility service.
fn is_accessibility_list(rows: &[Value], wayland: bool) -> bool {
    let number = |row: &Value, key: &str| row.get(key).and_then(Value::as_u64);
    wayland
        && rows.iter().all(|row| {
            let (pid, id) = (number(row, "pid"), number(row, "window_id"));
            // An app without a window is listed with the number of its process alone.
            pid.is_some() && (pid == id || pid == id.map(|id| id >> 16))
        })
}

fn process_name(pid: u32) -> String {
    let name = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|exe| Some(exe.file_name()?.to_string_lossy().into_owned()));
    name.or_else(|| std::fs::read_to_string(format!("/proc/{pid}/comm")).ok())
        .map(|name| name.trim().to_string())
        .unwrap_or_default()
}

/// Whether an agent must leave this process alone: another running Saint, whose approvals are
/// the person's to give, or a system prompt for a password or a permission.
fn is_protected(process: &str, own: &str) -> bool {
    let process = process.to_ascii_lowercase();
    (!own.is_empty() && process == own.to_ascii_lowercase())
        || PROTECTED.iter().any(|name| process.contains(name))
}

fn own_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.file_name()?.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

fn protected() -> Refusal {
    Refusal::new(
        "protected_window",
        "Saint's own windows and the system's password and permission prompts are the user's to answer. Hand this step back to the user.",
    )
}

pub(super) fn terminal() -> Refusal {
    Refusal::new(
        "shell_not_allowed",
        "Computer does not work in a terminal: its commands would go around the user's approvals. Use your own shell tool. Nothing was sent.",
    )
}

pub(super) fn is_terminal(process: &str) -> bool {
    TERMINALS.contains(&process.to_ascii_lowercase().as_str())
}

/// Whether these keys can write a password: letters can, a shortcut or a named key cannot.
fn writes_letters(args: &Map<String, Value>) -> bool {
    let Some(key) = args.get("key").and_then(Value::as_str) else {
        return true;
    };
    let modifiers = args.get("modifiers").and_then(Value::as_array);
    let shortcut = modifiers.into_iter().flatten().any(|name| name != "shift");
    key.chars().count() == 1 && !shortcut
}

fn focus_refusal(role: Option<u32>) -> Option<Refusal> {
    match role {
        Some(PASSWORD_ROLE_NUMBER) => Some(password_field()),
        Some(TERMINAL_ROLE_NUMBER) => Some(terminal()),
        // It did not say what it is.
        None => Some(focus_unknown()),
        Some(_) => None,
    }
}

fn focus_unknown() -> Refusal {
    Refusal::new(
        "focus_unknown",
        "This window does not say which field has the keyboard, so it could be a password field. Fill the field with computer_set_value, click into it first, or ask the user to type. Nothing was sent.",
    )
}

fn not_focused() -> Refusal {
    Refusal::new(
        "window_not_focused",
        "The keyboard is at another window now. Click into this one first with computer_click at a place, then type. Nothing was sent.",
    )
}

fn password_field() -> Refusal {
    Refusal::new(
        "protected_field",
        "Passwords are the user's to type. Hand this step back to the user.",
    )
}

fn press_action(names: &[String]) -> Option<i32> {
    PRESSES.iter().find_map(|wanted| {
        let at = names
            .iter()
            .position(|name| name.eq_ignore_ascii_case(wanted))?;
        i32::try_from(at).ok()
    })
}

fn clean(text: &str) -> String {
    // Apps put this mark where a picture or another control sits in a text.
    text.replace('\u{fffc}', " ").trim().to_string()
}

impl Accessibility {
    async fn bus(&self) -> Result<Connection, Refusal> {
        let mut slot = self.bus.lock().await;
        if let Some(bus) = slot.as_ref().filter(|bus| !bus.is_closed()) {
            return Ok(bus.clone());
        }
        let connect = async {
            let session = Connection::session().await?;
            let address: String = session
                .call_method(
                    Some("org.a11y.Bus"),
                    "/org/a11y/bus",
                    Some("org.a11y.Bus"),
                    "GetAddress",
                    &(),
                )
                .await?
                .body()
                .deserialize()?;
            zbus::connection::Builder::address(address.as_str())?
                .build()
                .await
        };
        let bus = tokio::time::timeout(ACTION_TIMEOUT, connect)
            .await
            .map_err(|_| unavailable("timed out"))?
            .map_err(unavailable)?;
        *slot = Some(bus.clone());
        Ok(bus)
    }

    /// Corrects the driver's window list. Taken from the accessibility service, it also holds
    /// surfaces that the desktop keeps hidden, so the shown windows replace it. `None` keeps it.
    pub async fn correct_list(&self, rows: &[Value]) -> Option<Value> {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|name| !name.is_empty());
        let from_accessibility = is_accessibility_list(rows, wayland);
        let titles = rows.iter().filter(|_| !from_accessibility);
        let titles = titles.filter_map(|row| {
            let pid = u32::try_from(row.get("pid")?.as_u64()?).ok()?;
            let title = row.get("title")?.as_str()?;
            Some(((pid, row.get("window_id")?.as_u64()?), title.to_string()))
        });
        *self.titles.lock().unwrap_or_else(|e| e.into_inner()) = titles.collect();
        if !from_accessibility {
            return None;
        }
        self.list_windows().await.ok()
    }

    async fn list_windows(&self) -> Result<Value, Refusal> {
        let reader = Reader::new(self.bus().await?);
        let mut rows = Vec::new();
        let windows = reader.windows(None).await?;
        {
            let mut names = self.names.lock().unwrap_or_else(|e| e.into_inner());
            if names.len() > REMEMBERED_NAMES {
                names.retain(|_, known| windows.iter().any(|window| window.object == *known));
            }
        }
        for window in windows {
            let extents = reader.extents(&window.object).await;
            let (x, y, width, height) = extents.unwrap_or_default();
            if width <= 0 || height <= 0 {
                continue;
            }
            rows.push(json!({
                "app_name": window.app,
                "title": window.title,
                "pid": window.pid,
                "window_id": self.name(&window),
                "bounds": { "x": x, "y": y, "width": width, "height": height },
                "is_on_screen": true,
                "keyboard_focused": window.states & state::ACTIVE != 0,
                "z_index": null,
            }));
        }
        Ok(json!({ "windows": rows }))
    }

    /// The number that stays with this window.
    fn name(&self, window: &Window) -> u64 {
        let mut names = self.names.lock().unwrap_or_else(|e| e.into_inner());
        let known = names
            .iter()
            .find(|((pid, _), object)| *pid == window.pid && **object == window.object);
        if let Some(((_, id), _)) = known {
            return *id;
        }
        let mut id = window.listed_id;
        while names.contains_key(&(window.pid, id)) {
            id += 1;
        }
        names.insert((window.pid, id), window.object.clone());
        id
    }

    fn named(&self, pid: u32, id: u64) -> Option<Object> {
        let names = self.names.lock().unwrap_or_else(|e| e.into_inner());
        names.get(&(pid, id)).cloned()
    }

    /// What the driver calls the window now. `None` when the number is the driver's own.
    pub async fn driver_id(&self, pid: u32, id: u64) -> Option<Result<u64, Refusal>> {
        let object = self.named(pid, id)?;
        let windows = async { Reader::new(self.bus().await?).windows(Some(pid)).await };
        Some(match windows.await {
            Ok(windows) => {
                let window = windows.iter().find(|window| window.object == object);
                window.map(|window| window.listed_id).ok_or_else(gone)
            }
            Err(refusal) => Err(refusal),
        })
    }

    async fn window(&self, reader: &Reader, pid: u32, id: u64) -> Result<Window, Refusal> {
        let mut windows = reader.windows(Some(pid)).await?;
        let title = {
            let titles = self.titles.lock().unwrap_or_else(|e| e.into_inner());
            titles.get(&(pid, id)).cloned()
        };
        let Some(title) = title else {
            let object = self.named(pid, id).ok_or_else(gone)?;
            let window = windows.into_iter().find(|window| window.object == object);
            return window.ok_or_else(gone);
        };
        windows.retain(|window| window.title == title);
        if windows.len() > 1 {
            return Err(Refusal::new(
                "ambiguous_window",
                "This app has several windows with the same title, so the right one cannot be told apart.",
            ));
        }
        windows.pop().ok_or_else(gone)
    }

    /// The controls of one window, in the driver's shape, each with a `ref` that `prepare` takes.
    pub async fn read_window(&self, pid: u32, id: u64, limit: usize) -> Result<Value, Refusal> {
        let reader = Reader::new(self.bus().await?);
        let window = self.window(&reader, pid, id).await?;
        let started = Instant::now();
        let (mut elements, mut references) = (Vec::new(), HashMap::new());
        let (mut complete, mut visited) = (true, 0usize);
        let mut pending = vec![window.object.clone()];
        while let Some(object) = pending.pop() {
            visited += 1;
            if elements.len() >= limit || visited > MAX_VISITED || started.elapsed() > READ_BUDGET {
                complete = false;
                break;
            }
            let Some(control) = reader.control(&object).await else {
                // It may have closed while the window was read.
                complete = false;
                continue;
            };
            let shown = state::SHOWING | state::VISIBLE;
            if control.states & shown != shown || control.states & state::DEFUNCT != 0 {
                continue;
            }
            // Nothing below a password field is anyone's to read.
            if control.role != PASSWORD_ROLE {
                let (children, all) = reader.children(&object).await;
                complete &= all;
                pending.extend(children.into_iter().rev());
            }
            if object == window.object {
                continue;
            }
            if let Some((mut element, can_act)) = reader.describe(&control).await {
                if can_act {
                    let reference = control.reference(&window.object);
                    element.insert("ref".into(), json!(reference));
                    references.insert(reference, object);
                }
                elements.push(Value::Object(element));
            }
        }
        self.remember(window.object, references);
        Ok(json!({
            "pid": pid,
            "window_id": id,
            "window_title": window.title,
            "elements": elements,
            "elements_complete": complete,
        }))
    }

    fn remember(&self, window: Object, references: HashMap<String, Object>) {
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.retain(|(known, _)| known != &window);
        seen.push_back((window, references));
        while seen.len() > REMEMBERED_WINDOWS {
            seen.pop_front();
        }
    }

    /// Finds the control a `ref` names and checks that it is still what the agent read.
    pub async fn prepare(
        &self,
        args: &Map<String, Value>,
        value: Option<&str>,
        is_own: impl Fn(u32) -> bool,
    ) -> Result<Prepared, Refusal> {
        let number = |key: &str| args.get(key).and_then(Value::as_u64);
        let pid = number("pid").and_then(|pid| u32::try_from(pid).ok());
        let reference = args.get("ref").and_then(Value::as_str);
        let (Some(pid), Some(id), Some(reference)) = (pid, number("window_id"), reference) else {
            return Err(Refusal::new(
                "invalid_arguments",
                "A control is named by pid, window_id and ref.",
            ));
        };
        if is_own(pid) || is_protected(&process_name(pid), &own_name()) {
            return Err(protected());
        }
        let reader = Reader::new(self.bus().await?);
        let window = self.window(&reader, pid, id).await?;
        let object = {
            let seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            let known = seen.iter().find(|(known, _)| *known == window.object);
            known.and_then(|(_, references)| references.get(reference).cloned())
        };
        let object = object.ok_or_else(stale)?;
        let control = reader.control(&object).await.ok_or_else(stale)?;
        let shown = state::SHOWING | state::VISIBLE;
        if control.reference(&window.object) != reference
            || control.states & shown != shown
            || control.states & state::DEFUNCT != 0
        {
            return Err(stale());
        }
        if !control.enabled() {
            return Err(Refusal::new(
                "control_disabled",
                "The app has this control disabled. Nothing was sent.",
            ));
        }
        if window.states & state::MODAL == 0 {
            let windows = reader.windows(Some(pid)).await?;
            let dialog = windows
                .iter()
                .find(|other| other.object != window.object && other.states & state::MODAL != 0);
            if let Some(dialog) = dialog {
                return Err(Refusal::new(
                    "blocked_by_dialog",
                    &format!(
                        "The dialog \"{}\" of this app has to be answered first. Nothing was sent.",
                        dialog.title
                    ),
                ));
            }
        }
        let step = match value {
            None => reader.press_step(&control).await?,
            Some(value) => fill_step(&control, value)?,
        };
        Ok(Prepared { control, step })
    }

    /// Whether what is typed now reaches the window that is meant, and no password field. Returns
    /// where the keyboard is.
    pub async fn keyboard_is_at(&self, args: &Map<String, Value>) -> Result<Keyboard, Refusal> {
        let number = |key: &str| args.get(key).and_then(Value::as_u64);
        let pid = number("pid").and_then(|pid| u32::try_from(pid).ok());
        let (Some(pid), Some(id)) = (pid, number("window_id")) else {
            return Err(Refusal::new(
                "invalid_arguments",
                "Typing needs the window it is meant for. Nothing was sent.",
            ));
        };
        let reader = Reader::new(self.bus().await?);
        let window = self.window(&reader, pid, id).await?;
        if pid == std::process::id() || is_protected(&process_name(pid), &own_name()) {
            return Err(protected());
        }
        if is_terminal(&process_name(pid)) {
            return Err(terminal());
        }
        if window.states & state::ACTIVE == 0 {
            return Err(not_focused());
        }
        let started = Instant::now();
        let mut focused = None;
        let mut pending = vec![window.object.clone()];
        while let Some(object) = pending.pop() {
            if started.elapsed() > READ_BUDGET {
                break;
            }
            let Some(states) = reader.states(&object).await else {
                continue;
            };
            if states & state::SHOWING == 0 {
                continue;
            }
            // The window itself has the focus where an app does not name its fields.
            if states & state::FOCUSED != 0 && object != window.object {
                if let Some(refusal) = focus_refusal(reader.role_number(&object).await) {
                    return Err(refusal);
                }
                focused = Some(object.clone());
            }
            pending.extend(reader.children(&object).await.0);
        }
        if focused.is_none() && writes_letters(args) {
            return Err(focus_unknown());
        }
        Ok(Keyboard {
            window: window.object,
            field: focused,
        })
    }

    /// Whether the keyboard is still where `keyboard_is_at` found it.
    pub async fn keyboard_stays_at(
        &self,
        known: &Keyboard,
        args: &Map<String, Value>,
    ) -> Result<(), Refusal> {
        let reader = Reader::new(self.bus().await?);
        let has = |states: Option<u64>, wanted: u64| states.is_some_and(|s| s & wanted != 0);
        if !has(reader.states(&known.window).await, state::ACTIVE) {
            return Err(not_focused());
        }
        if let Some(field) = &known.field {
            if has(reader.states(field).await, state::FOCUSED) {
                return focus_refusal(reader.role_number(field).await).map_or(Ok(()), Err);
            }
        }
        // Another field of the same window: it may be one for a password.
        self.keyboard_is_at(args).await.map(drop)
    }

    /// A place on the screen says nothing about the window there, so nothing is clicked while a
    /// question for a password or a permission is open anywhere.
    pub async fn no_prompt_is_open(&self) -> Result<(), Refusal> {
        let windows = Reader::new(self.bus().await?).windows(None).await?;
        let (own, name) = (std::process::id(), own_name());
        let asks =
            |window: &Window| window.pid != own && is_protected(&process_name(window.pid), &name);
        if windows.iter().any(asks) {
            return Err(protected());
        }
        Ok(())
    }

    /// Sends the action once. It is never repeated, whatever the app answers.
    pub async fn perform(&self, prepared: Prepared) -> Result<Value, Problem> {
        let reader = Reader::new(self.bus().await?);
        let Prepared { control, step } = prepared;
        let object = &control.object;
        let accepted = match &step {
            Step::Press(action) => {
                reader
                    .ask::<bool>(object, ACTION, "DoAction", action, ACTION_TIMEOUT)
                    .await
            }
            Step::Fill(text) => {
                let name = "SetTextContents";
                reader
                    .ask::<bool>(object, EDITABLE_TEXT, name, text, ACTION_TIMEOUT)
                    .await
            }
            Step::Number(value) => {
                let value = zbus::zvariant::Value::from(*value);
                let body = (VALUE, "CurrentValue", value);
                reader
                    .ask::<()>(object, PROPERTIES, "Set", &body, ACTION_TIMEOUT)
                    .await
                    .map(|()| true)
            }
        };
        match accepted {
            Ok(true) => {}
            Ok(false) => {
                return Err(Refusal::new(
                    "control_refused",
                    "The app did not carry out this action.",
                )
                .into())
            }
            Err(error) => {
                return Err(Problem::Unknown(format!(
                    "The app did not confirm the action: {error}. Look at the desktop before deciding what to do next, and do not repeat the action."
                )))
            }
        }
        Ok(reader.effect(&control, &step).await)
    }
}

fn fill_step(control: &Control, value: &str) -> Result<Step, Refusal> {
    if control.role == PASSWORD_ROLE {
        return Err(password_field());
    }
    if value.chars().count() > MAX_VALUE_CHARS || value.contains('\0') {
        return Err(Refusal::new(
            "invalid_arguments",
            "The value is too long or holds a character no field accepts.",
        ));
    }
    if control.accepts_text() {
        return Ok(Step::Fill(value.to_string()));
    }
    if control.has(VALUE) {
        let number = value.trim().parse::<f64>().ok().filter(|n| n.is_finite());
        return number
            .map(Step::Number)
            .ok_or_else(|| Refusal::new("invalid_arguments", "This control takes only a number."));
    }
    Err(Refusal::new(
        "control_not_editable",
        "This control does not accept a value through the accessibility service. Nothing was sent.",
    ))
}

/// One connection's questions to the apps.
struct Reader {
    bus: Connection,
}

type Reference = (String, OwnedObjectPath);

impl Reader {
    fn new(bus: Connection) -> Self {
        Self { bus }
    }

    async fn ask<T: DeserializeOwned + Type>(
        &self,
        object: &Object,
        interface: &str,
        member: &str,
        body: &(impl serde::Serialize + DynamicType),
        limit: Duration,
    ) -> Result<T, String> {
        let call = self.bus.call_method(
            Some(object.owner.as_str()),
            object.path.as_str(),
            Some(interface),
            member,
            body,
        );
        let reply = tokio::time::timeout(limit, call)
            .await
            .map_err(|_| "no answer in time".to_string())?
            .map_err(|error| error.to_string())?;
        let body = reply.body();
        body.deserialize::<T>().map_err(|error| error.to_string())
    }

    async fn get<T: DeserializeOwned + Type>(
        &self,
        object: &Object,
        interface: &str,
        member: &str,
        body: &(impl serde::Serialize + DynamicType),
    ) -> Option<T> {
        self.ask(object, interface, member, body, ANSWER_TIMEOUT)
            .await
            .ok()
    }

    async fn property<T: TryFrom<OwnedValue>>(
        &self,
        object: &Object,
        interface: &str,
        name: &str,
    ) -> Option<T> {
        let value: OwnedValue = self
            .get(object, PROPERTIES, "Get", &(interface, name))
            .await?;
        T::try_from(value).ok()
    }

    async fn states(&self, object: &Object) -> Option<u64> {
        let words: Vec<u32> = self.get(object, ACCESSIBLE, "GetState", &()).await?;
        let word = |at: usize| u64::from(words.get(at).copied().unwrap_or(0));
        Some(word(0) | (word(1) << 32))
    }

    /// An object's children and whether these are all of them.
    async fn role_number(&self, object: &Object) -> Option<u32> {
        self.get(object, ACCESSIBLE, "GetRole", &()).await
    }

    async fn children(&self, object: &Object) -> (Vec<Object>, bool) {
        let found: Option<Vec<Reference>> = self.get(object, ACCESSIBLE, "GetChildren", &()).await;
        let Some(found) = found else {
            return (Vec::new(), false);
        };
        let all = found.len() <= MAX_CHILDREN;
        let children = found.into_iter().take(MAX_CHILDREN);
        let children = children.map(|(owner, path)| Object {
            owner,
            path: path.as_str().to_string(),
        });
        let real = |child: &Object| {
            // A web view or an embedded window is another connection of the same app.
            child.owner.starts_with(':') && child.path != "/org/a11y/atspi/null"
        };
        (children.filter(real).collect(), all)
    }

    async fn extents(&self, object: &Object) -> Option<(i32, i32, i32, i32)> {
        self.get::<((i32, i32, i32, i32),)>(object, COMPONENT, "GetExtents", &0u32)
            .await
            .map(|(extents,)| extents)
    }

    /// The shown windows of every app, or of one process.
    async fn windows(&self, only: Option<u32>) -> Result<Vec<Window>, Refusal> {
        let registry = Object::root(REGISTRY);
        let apps: Vec<Reference> = self
            .ask(&registry, ACCESSIBLE, "GetChildren", &(), ACTION_TIMEOUT)
            .await
            .map_err(unavailable)?;
        let daemon = Object {
            owner: "org.freedesktop.DBus".into(),
            path: "/org/freedesktop/DBus".into(),
        };
        let mut counts: HashMap<u32, usize> = HashMap::new();
        let mut windows = Vec::new();
        for (owner, path) in apps.into_iter().take(MAX_APPS) {
            let app = Object {
                owner,
                path: path.as_str().to_string(),
            };
            let pid: Option<u32> = self
                .get(
                    &daemon,
                    "org.freedesktop.DBus",
                    "GetConnectionUnixProcessID",
                    &app.owner,
                )
                .await;
            let Some(pid) = pid.filter(|pid| only.map_or(true, |only| only == *pid)) else {
                continue;
            };
            let (objects, answered) = self.children(&app).await;
            if !answered && objects.is_empty() {
                if only.is_some() {
                    return Err(not_answering());
                }
                continue;
            }
            let name: Option<String> = self.property(&app, ACCESSIBLE, "Name").await;
            let name = name
                .map(|name| clean(&name))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| process_name(pid));
            for object in objects {
                let count = counts.entry(pid).or_default();
                let listed = listed_id(pid, *count);
                *count += 1;
                let (Some(listed_id), Some(states)) = (listed, self.states(&object).await) else {
                    continue;
                };
                let shown = state::SHOWING | state::VISIBLE;
                if states & shown != shown {
                    continue;
                }
                let title: Option<String> = self.property(&object, ACCESSIBLE, "Name").await;
                windows.push(Window {
                    object,
                    listed_id,
                    pid,
                    app: name.clone(),
                    title: title.unwrap_or_default(),
                    states,
                });
            }
        }
        Ok(windows)
    }

    async fn control(&self, object: &Object) -> Option<Control> {
        let (states, number, role, name, interfaces) = tokio::join!(
            self.states(object),
            self.get::<u32>(object, ACCESSIBLE, "GetRole", &()),
            self.get::<String>(object, ACCESSIBLE, "GetRoleName", &()),
            self.property::<String>(object, ACCESSIBLE, "Name"),
            self.get::<Vec<String>>(object, ACCESSIBLE, "GetInterfaces", &()),
        );
        let number = number?;
        let role = match role?.as_str() {
            _ if number == PASSWORD_ROLE_NUMBER => PASSWORD_ROLE.to_string(),
            // The driver and older apps use the long name.
            "button" => "push button".to_string(),
            role => role.to_string(),
        };
        let mut control = Control {
            object: object.clone(),
            role,
            label: clean(&name.unwrap_or_default()),
            states: states?,
            interfaces: interfaces.unwrap_or_default(),
        };
        if control.label.is_empty() && control.states & state::EDITABLE != 0 {
            control.label = self.label_beside(object).await;
        }
        Some(control)
    }

    /// The text of the label that belongs to a field, for a field without a name.
    async fn label_beside(&self, object: &Object) -> String {
        const LABELLED_BY: u32 = 2;
        let relations: Option<Vec<(u32, Vec<Reference>)>> =
            self.get(object, ACCESSIBLE, "GetRelationSet", &()).await;
        let label = relations.into_iter().flatten().find_map(|(kind, targets)| {
            let target = targets.into_iter().next();
            target.filter(|_| kind == LABELLED_BY)
        });
        let Some((owner, path)) = label else {
            return String::new();
        };
        let label = Object {
            owner,
            path: path.as_str().to_string(),
        };
        let name: Option<String> = self.property(&label, ACCESSIBLE, "Name").await;
        clean(&name.unwrap_or_default())
    }

    async fn text(&self, object: &Object, limit: i32) -> Option<String> {
        self.get(object, TEXT, "GetText", &(0i32, limit)).await
    }

    async fn value(&self, control: &Control) -> Option<String> {
        if control.role == PASSWORD_ROLE {
            return None;
        }
        // The name of a label or a button is already its text.
        let editable = control.states & state::EDITABLE != 0;
        if control.has(TEXT) && (editable || control.label.is_empty()) {
            let text = clean(&self.text(&control.object, MAX_TEXT).await?);
            return (!text.is_empty()).then_some(text);
        }
        if control.has(VALUE) {
            let number: f64 = self
                .property(&control.object, VALUE, "CurrentValue")
                .await?;
            return Some(number.to_string());
        }
        None
    }

    /// A control as the driver reports one, and whether an agent can act on it. `None` for
    /// layout that says nothing.
    async fn describe(&self, control: &Control) -> Option<(Map<String, Value>, bool)> {
        let value = self.value(control).await;
        let editable = control.accepts_text() || control.has(VALUE);
        if control.label.is_empty() && value.is_none() && !editable {
            return None;
        }
        let pressable = control.role != PASSWORD_ROLE
            && !control.accepts_text()
            && control.has(ACTION)
            && press_action(&self.action_names(control).await).is_some();
        let mut element = Map::new();
        element.insert("role".into(), json!(control.role));
        element.insert("label".into(), json!(control.label));
        element.insert("enabled".into(), json!(control.enabled()));
        if let Some(value) = value {
            element.insert("value".into(), json!(value));
        }
        if let Some(selected) = control.selected() {
            element.insert("selected".into(), json!(selected));
        }
        if control.states & state::FOCUSED != 0 {
            element.insert("focused".into(), json!(true));
        }
        if editable {
            element.insert("editable".into(), json!(true));
        }
        Some((element, control.enabled() && (pressable || editable)))
    }

    async fn action_names(&self, control: &Control) -> Vec<String> {
        let count: Option<i32> = self.property(&control.object, ACTION, "NActions").await;
        let mut names = Vec::new();
        for at in 0..count.unwrap_or(0).clamp(0, 16) {
            let name = self.get(&control.object, ACTION, "GetName", &at).await;
            names.push(name.unwrap_or_default());
        }
        names
    }

    async fn press_step(&self, control: &Control) -> Result<Step, Refusal> {
        if control.role == PASSWORD_ROLE || control.accepts_text() {
            return Err(Refusal::new(
                "control_is_a_field",
                "This is a text field. Fill it with computer_set_value. Nothing was sent.",
            ));
        }
        let action = press_action(&self.action_names(control).await);
        action.map(Step::Press).ok_or_else(|| {
            Refusal::new(
                "control_not_pressable",
                "The app offers no action that stands for a click on this control. Nothing was sent.",
            )
        })
    }

    /// The box an entry of an open drop-down list belongs to.
    async fn drop_down_of(&self, entry: &Control) -> Option<Object> {
        const COMBO_BOX: u32 = 11;
        let mut object = entry.object.clone();
        for _ in 0..4 {
            let (owner, path): Reference = self.property(&object, ACCESSIBLE, "Parent").await?;
            object = Object {
                owner,
                path: path.as_str().to_string(),
            };
            let role: Option<u32> = self.get(&object, ACCESSIBLE, "GetRole", &()).await;
            if role? == COMBO_BOX {
                return Some(object);
            }
        }
        None
    }

    /// What the app shows after the action. Only a value or a switch proves an effect.
    async fn effect(&self, control: &Control, step: &Step) -> Value {
        let object = &control.object;
        let before = control.selected();
        let drop_down = match step {
            Step::Press(_) if control.role == "list item" => self.drop_down_of(control).await,
            _ => None,
        };
        let started = Instant::now();
        loop {
            let proof = match step {
                Step::Fill(text) => {
                    let limit = i32::try_from(MAX_VALUE_CHARS + 1).unwrap_or(i32::MAX);
                    let now = self.text(object, limit).await;
                    // One-line fields end the text at a line break.
                    (now.as_ref() == Some(text)).then(|| json!({ "effect": "verified" }))
                }
                Step::Number(value) => {
                    let now: Option<f64> = self.property(object, VALUE, "CurrentValue").await;
                    let same = now.is_some_and(|now| (now - value).abs() < 1e-6);
                    same.then(|| json!({ "effect": "verified" }))
                }
                Step::Press(_) if drop_down.is_some() => {
                    // Qt only highlights the entry, which is not a choice yet.
                    let chosen: Option<String> = match &drop_down {
                        Some(list) => self.property(list, ACCESSIBLE, "Name").await,
                        None => None,
                    };
                    let chosen = chosen.is_some_and(|name| clean(&name) == control.label);
                    chosen.then(|| json!({ "effect": "verified", "selected": true }))
                }
                Step::Press(_) if before.is_some() => {
                    let states = self.states(object).await;
                    let now = states.and_then(|states| {
                        Control {
                            object: object.clone(),
                            role: control.role.clone(),
                            label: String::new(),
                            states,
                            interfaces: Vec::new(),
                        }
                        .selected()
                    });
                    now.filter(|_| now != before)
                        .map(|now| json!({ "effect": "verified", "selected": now }))
                }
                Step::Press(_) => {
                    return json!({
                        "effect": "dispatched-unknown",
                        "message": "The app accepted the press. Read the window to see what it did.",
                    })
                }
            };
            if let Some(proof) = proof {
                return proof;
            }
            if started.elapsed() >= EFFECT_WAIT {
                break;
            }
            tokio::time::sleep(EFFECT_POLL).await;
        }
        json!({
            "effect": "dispatched-unknown",
            "message": match step {
                Step::Press(_) if drop_down.is_some() => "The entry is highlighted, but the drop-down list does not show it as chosen. Some apps take the choice only from the pointer or the keyboard: ask the user to confirm it.",
                Step::Press(_) => "The app accepted the press, but the control still shows its old state. Read the window before pressing again.",
                _ => "The app accepted the value, but the field shows something else. Read the window to see what it kept.",
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control(role: &str, label: &str, states: u64, interfaces: &[&str]) -> Control {
        Control {
            object: Object {
                owner: ":1.5".into(),
                path: "/x/1".into(),
            },
            role: role.into(),
            label: label.into(),
            states,
            interfaces: interfaces.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn letters_go_only_to_a_known_field_that_takes_no_password_and_no_command() {
        let code = |role| focus_refusal(role).map(|refusal| refusal.code);
        assert_eq!(code(Some(PASSWORD_ROLE_NUMBER)), Some("protected_field"));
        assert_eq!(code(Some(TERMINAL_ROLE_NUMBER)), Some("shell_not_allowed"));
        assert_eq!(code(None), Some("focus_unknown"));
        assert_eq!(code(Some(61)), None);
        assert!(is_terminal("Konsole") && is_terminal("gnome-terminal-server"));
        assert!(!is_terminal("kate") && !is_terminal("steam"));
        let letters = |args: Value| writes_letters(args.as_object().unwrap());
        assert!(letters(json!({ "text": "x" })) && letters(json!({ "key": "a" })));
        assert!(letters(json!({ "key": "a", "modifiers": ["shift"] })));
        assert!(!letters(json!({ "key": "a", "modifiers": ["ctrl"] })));
        assert!(!letters(json!({ "key": "PageDown" })));
    }

    #[test]
    fn a_reference_dies_when_the_control_becomes_another_one() {
        let window = Object::root(":1.5");
        let save = control("push button", "Save", 0, &[]).reference(&window);
        assert_eq!(
            save,
            control("push button", "Save", state::FOCUSED, &[]).reference(&window)
        );
        assert_ne!(
            save,
            control("push button", "Delete", 0, &[]).reference(&window)
        );
        assert_ne!(
            save,
            control("push button", "Save", 0, &[]).reference(&Object::root(":1.6"))
        );
    }

    #[test]
    fn the_action_that_stands_for_a_click_is_chosen_by_name() {
        let names = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(press_action(&names(&["SetFocus", "Press"])), Some(1));
        assert_eq!(press_action(&names(&["ShowMenu", "Press"])), Some(1));
        assert_eq!(press_action(&names(&["ShowMenu"])), Some(0));
        assert_eq!(press_action(&names(&["SetFocus"])), None);
        assert_eq!(press_action(&[]), None);
    }

    #[test]
    fn passwords_and_locked_fields_are_never_filled() {
        let text = [TEXT, EDITABLE_TEXT];
        let code = |control: Control, value: &str| match fill_step(&control, value) {
            Ok(_) => None,
            Err(refusal) => Some(refusal.code),
        };
        assert_eq!(code(control("text", "", state::EDITABLE, &text), "x"), None);
        assert_eq!(
            code(
                control(PASSWORD_ROLE, "Password", state::EDITABLE, &text),
                "x"
            ),
            Some("protected_field")
        );
        let locked = state::EDITABLE | state::READ_ONLY;
        assert_eq!(
            code(control("text", "", locked, &text), "x"),
            Some("control_not_editable")
        );
        assert_eq!(code(control("slider", "Volume", 0, &[VALUE]), "40"), None);
        assert_eq!(
            code(control("slider", "Volume", 0, &[VALUE]), "loud"),
            Some("invalid_arguments")
        );
    }

    #[test]
    fn the_list_of_a_display_server_is_kept() {
        let row = |pid: u64, id: u64| json!({ "pid": pid, "window_id": id });
        let listed = [row(700, 700 << 16), row(700, (700 << 16) | 1), row(9, 9)];
        assert!(is_accessibility_list(&listed, true));
        assert!(is_accessibility_list(&[], true));
        assert!(!is_accessibility_list(&listed, false));
        assert!(!is_accessibility_list(&[row(700, 0x2c0_0003)], true));
    }

    #[test]
    fn prompts_and_other_saints_are_left_to_the_person() {
        for process in [
            "polkit-kde-authentication-agent-1",
            "pinentry-qt",
            "saint-desktop",
        ] {
            assert!(is_protected(process, "saint-desktop"), "{process}");
        }
        assert!(!is_protected("kate", "saint-desktop"));
        assert!(!is_protected("kate", ""));
    }
}
