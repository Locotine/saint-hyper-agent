// FILE: cua_host/linux_input.rs
// Purpose: Moves the person's own pointer and types on their keyboard (Linux), with their consent.
// Layer: Desktop Computer-Use host.
//
// X11 takes the input through XTEST. Under Wayland the desktop's RemoteDesktop portal does it:
// the desktop asks the person first, and gives Saint a key of the whole desktop that stops the
// agent. Whatever is pressed is written down before it is sent and let go again when the action
// ends, fails or is stopped.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use tokio::sync::watch;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value as Variant};
use zbus::{Connection, MatchRule, MessageStream};

use super::admission::Refusal;

const KEY_GAP: Duration = Duration::from_millis(12);
const CLICK_GAP: Duration = Duration::from_millis(60);
const DRAG_STEPS: u32 = 20;
const MAX_TEXT: usize = 2_000;
const MAX_NOTCHES: u64 = 20;

/// Something that stays down until it is let go.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
    Key(u32),
    Button(Button),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Button {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    /// A place as parts of the width and the height of the screen.
    Move(f64, f64),
    Down(Held),
    Up(Held),
    /// Notches of the wheel, to the right and down.
    Wheel(i32, i32),
    Pause(Duration),
    /// The keyboard may have moved elsewhere, so look again before going on.
    Look,
}

/// How many characters are typed before the next look at where the keyboard is.
const LOOK_AFTER: usize = 10;

/// Looks whether the keyboard is still where the text belongs.
pub(super) type Look<'a> = &'a (dyn Fn() -> LookResult<'a> + Sync);
pub(super) type LookResult<'a> = Pin<Box<dyn Future<Output = Result<(), Refusal>> + Send + 'a>>;

pub(super) struct Plan(Vec<Step>);

fn invalid(message: &str) -> Refusal {
    Refusal::new("invalid_arguments", &format!("{message} Nothing was sent."))
}

/// The keysym of a key by the names `computer_press_key` takes.
fn keysym(name: &str) -> Option<u32> {
    let mut letters = name.chars();
    if let (Some(letter), None) = (letters.next(), letters.next()) {
        return keysym_of(letter);
    }
    let name = name.to_ascii_lowercase();
    if let Some(number) = name.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        return (1..=12).contains(&number).then_some(0xffbd + number);
    }
    Some(match name.as_str() {
        "enter" | "return" => 0xff0d,
        "tab" => 0xff09,
        "space" => 0x20,
        "backspace" => 0xff08,
        "delete" => 0xffff,
        "insert" => 0xff63,
        "escape" | "esc" => 0xff1b,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        "arrowup" | "up" => 0xff52,
        "arrowdown" | "down" => 0xff54,
        "arrowleft" | "left" => 0xff51,
        "arrowright" | "right" => 0xff53,
        "ctrl" => 0xffe3,
        "shift" => 0xffe1,
        "alt" => 0xffe9,
        "meta" => 0xffeb,
        _ => return None,
    })
}

/// Only what every keyboard has; the rest depends on the layout and could come out as another
/// letter.
fn keysym_of(letter: char) -> Option<u32> {
    match letter {
        '\n' => Some(0xff0d),
        '\t' => Some(0xff09),
        ' '..='~' => Some(letter as u32),
        _ => None,
    }
}

pub(super) fn is_escape(args: &Map<String, Value>) -> bool {
    let key = args.get("key").and_then(Value::as_str).unwrap_or_default();
    keysym(key) == Some(0xff1b)
}

impl Plan {
    /// `picture` is the size of the last picture of the screen, in which places are given.
    pub fn new(
        name: &str,
        args: &Map<String, Value>,
        picture: Option<(f64, f64)>,
    ) -> Result<Self, Refusal> {
        let number = |key: &str| args.get(key).and_then(Value::as_f64);
        let place = |x: &str, y: &str| -> Result<Step, Refusal> {
            let (Some(x), Some(y)) = (number(x), number(y)) else {
                return Err(invalid("A place needs both coordinates."));
            };
            let Some((width, height)) = picture else {
                return Err(Refusal::new(
                    "screen_not_seen",
                    "Places are pixels of a picture of the whole screen. Take one first with computer_get_state({include_screenshot:true}). Nothing was sent.",
                ));
            };
            if !(0.0..width).contains(&x) || !(0.0..height).contains(&y) {
                return Err(invalid(&format!(
                    "The place lies outside the last picture, which is {width}x{height}."
                )));
            }
            Ok(Step::Move(x / width, y / height))
        };
        let button = match args.get("button").and_then(Value::as_str) {
            None | Some("left") => Button::Left,
            Some("right") => Button::Right,
            Some("middle") => Button::Middle,
            Some(_) => return Err(invalid("There is no such button.")),
        };
        let button = Held::Button(button);
        let mut steps = Vec::new();
        match name {
            "click" => {
                steps.extend([place("x", "y")?, Step::Pause(CLICK_GAP)]);
                for _ in 0..number("count").unwrap_or(1.0).clamp(1.0, 3.0) as u32 {
                    steps.extend([Step::Down(button), Step::Pause(KEY_GAP), Step::Up(button)]);
                    steps.push(Step::Pause(CLICK_GAP));
                }
            }
            "drag" => {
                let (from, to) = (place("from_x", "from_y")?, place("to_x", "to_y")?);
                steps.extend([from, Step::Pause(CLICK_GAP), Step::Down(button)]);
                if let (Step::Move(x, y), Step::Move(to_x, to_y)) = (from, to) {
                    for step in 1..=DRAG_STEPS {
                        let part = f64::from(step) / f64::from(DRAG_STEPS);
                        steps.push(Step::Pause(KEY_GAP));
                        steps.push(Step::Move(x + (to_x - x) * part, y + (to_y - y) * part));
                    }
                }
                steps.extend([Step::Pause(CLICK_GAP), Step::Up(button)]);
            }
            "scroll" => {
                steps.extend([place("x", "y")?, Step::Pause(CLICK_GAP)]);
                let (x, y) = match args.get("direction").and_then(Value::as_str) {
                    Some("up") => (0, -1),
                    Some("down") => (0, 1),
                    Some("left") => (-1, 0),
                    Some("right") => (1, 0),
                    _ => return Err(invalid("Scrolling needs a direction.")),
                };
                let amount = args.get("amount").and_then(Value::as_u64).unwrap_or(3);
                for _ in 0..amount.clamp(1, MAX_NOTCHES) {
                    steps.extend([Step::Wheel(x, y), Step::Pause(KEY_GAP)]);
                }
            }
            "type_text" => {
                let text = args.get("text").and_then(Value::as_str).unwrap_or_default();
                if text.is_empty() || text.chars().count() > MAX_TEXT {
                    return Err(invalid("The text is empty or too long to type."));
                }
                if text.contains('\t') {
                    return Err(invalid("Tab moves the keyboard to another field. Type the text of one field at a time and press Tab with computer_press_key."));
                }
                let mut before = ' ';
                for (count, letter) in text.chars().enumerate() {
                    // Enter can send a form or open a window.
                    if count > 0 && (before == '\n' || count % LOOK_AFTER == 0) {
                        steps.push(Step::Look);
                    }
                    before = letter;
                    let Some(key) = keysym_of(letter) else {
                        return Err(Refusal::new(
                            "character_not_on_keyboard",
                            &format!("\"{letter}\" is not on every keyboard, so it cannot be typed safely. Fill the field with computer_set_value, or put the text on the clipboard and paste it. Nothing was sent."),
                        ));
                    };
                    steps.extend([Step::Down(Held::Key(key)), Step::Up(Held::Key(key))]);
                    steps.push(Step::Pause(KEY_GAP));
                }
            }
            "press_key" => {
                let modifiers = args.get("modifiers").and_then(Value::as_array);
                let mut keys = Vec::new();
                for modifier in modifiers.into_iter().flatten() {
                    let name = modifier.as_str().unwrap_or_default();
                    if !matches!(name, "ctrl" | "shift" | "alt" | "meta") {
                        return Err(invalid("There is no such modifier."));
                    }
                    keys.extend(keysym(name));
                }
                let key = args.get("key").and_then(Value::as_str).unwrap_or_default();
                // Shortcuts name a letter, not its capital.
                let key = if keys.is_empty() {
                    key.to_string()
                } else {
                    key.to_lowercase()
                };
                let key = keysym(&key).ok_or_else(|| invalid("There is no such key."))?;
                // Leaves the desktop for a text console, where nothing stops or shows the agent.
                let console = keys.contains(&0xffe3) && keys.contains(&0xffe9);
                if console && (0xffbe..=0xffc9).contains(&key) {
                    return Err(invalid("This shortcut leaves the desktop."));
                }
                keys.push(key);

                for key in &keys {
                    steps.extend([Step::Down(Held::Key(*key)), Step::Pause(KEY_GAP)]);
                }
                steps.extend(keys.iter().rev().map(|key| Step::Up(Held::Key(*key))));
            }
            _ => return Err(invalid("There is no such input.")),
        }
        Ok(Self(steps))
    }
}

/// How an action ended.
pub(super) enum End {
    Done,
    /// `true` when a part of it was sent.
    Stopped(bool),
    /// The keyboard went elsewhere while the text was typed.
    Moved(String),
    Failed(String),
}

fn failed(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// XTEST on a plain X11 desktop.
struct XTest {
    connection: RustConnection,
    root: u32,
    size: (f64, f64),
}

impl XTest {
    fn open() -> Result<Self, String> {
        let (connection, screen) = x11rb::connect(None).map_err(failed)?;
        let root = connection
            .setup()
            .roots
            .get(screen)
            .ok_or("no screen")?
            .root;
        let size = connection
            .get_geometry(root)
            .map_err(failed)?
            .reply()
            .map_err(failed)?;
        connection
            .xtest_get_version(2, 2)
            .map_err(failed)?
            .reply()
            .map_err(failed)?;
        Ok(Self {
            connection,
            root,
            size: (f64::from(size.width), f64::from(size.height)),
        })
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<(), String> {
        self.connection
            .xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, self.root, x, y, 0)
            .map_err(failed)?
            .check()
            .map_err(failed)
    }

    /// The key that gives a keysym, and whether it needs Shift.
    fn keycode(&self, keysym: u32) -> Result<(u8, bool), String> {
        let setup = self.connection.setup();
        let (first, last) = (setup.min_keycode, setup.max_keycode);
        let mapping = self
            .connection
            .get_keyboard_mapping(first, last - first + 1);
        let mapping = mapping.map_err(failed)?.reply().map_err(failed)?;
        let width = usize::from(mapping.keysyms_per_keycode).max(1);
        let found = [0, 1].into_iter().find_map(|level| {
            let mut keys = mapping.keysyms.chunks(width).zip(first..=last);
            let (_, code) = keys.find(|(symbols, _)| symbols.get(level) == Some(&keysym))?;
            Some((code, level == 1))
        });
        found.ok_or_else(|| "a character is not on this keyboard layout".to_string())
    }

    fn send(&self, step: Step) -> Result<(), String> {
        let press = |down: bool, held: Held| match held {
            Held::Key(keysym) => {
                let (code, shifted) = self.keycode(keysym)?;
                let shift = if shifted {
                    Some(self.keycode(0xffe1)?.0)
                } else {
                    None
                };
                if let Some(shift) = shift.filter(|_| down) {
                    self.fake(xproto::KEY_PRESS_EVENT, shift, 0, 0)?;
                }
                let kind = if down {
                    xproto::KEY_PRESS_EVENT
                } else {
                    xproto::KEY_RELEASE_EVENT
                };
                let sent = self.fake(kind, code, 0, 0);
                if let Some(shift) = shift.filter(|_| !down || sent.is_err()) {
                    self.fake(xproto::KEY_RELEASE_EVENT, shift, 0, 0)?;
                }
                sent
            }
            Held::Button(button) => {
                let number = match button {
                    Button::Left => 1,
                    Button::Middle => 2,
                    Button::Right => 3,
                };
                let kind = if down {
                    xproto::BUTTON_PRESS_EVENT
                } else {
                    xproto::BUTTON_RELEASE_EVENT
                };
                self.fake(kind, number, 0, 0)
            }
        };
        match step {
            Step::Move(x, y) => {
                let (width, height) = self.size;
                let (x, y) = ((x * width).round() as i16, (y * height).round() as i16);
                self.fake(xproto::MOTION_NOTIFY_EVENT, 0, x, y)
            }
            Step::Down(held) => press(true, held),
            Step::Up(held) => press(false, held),
            Step::Wheel(x, y) => {
                let number = match (x, y) {
                    (_, -1) => 4,
                    (_, 1) => 5,
                    (-1, _) => 6,
                    _ => 7,
                };
                self.fake(xproto::BUTTON_PRESS_EVENT, number, 0, 0)?;
                self.fake(xproto::BUTTON_RELEASE_EVENT, number, 0, 0)
            }
            Step::Pause(_) | Step::Look => Ok(()),
        }
    }
}

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const REMOTE: &str = "org.freedesktop.portal.RemoteDesktop";
const CAST: &str = "org.freedesktop.portal.ScreenCast";
const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";
const SESSION: &str = "org.freedesktop.portal.Session";
const STOP_ID: &str = "stop-computer";
const STOP_TRIGGER: &str = "CTRL+ALT+Escape";
/// The name of the entry in the desktop's menu, by which the portal knows Saint.
const DESKTOP_ENTRY: &str = "Saint Hyper Agent";
const ANSWER: Duration = Duration::from_secs(20);
/// The person has to read and answer the desktop's own question.
const CONSENT: Duration = Duration::from_secs(120);

type Options<'a> = HashMap<&'a str, Variant<'a>>;
type Results = HashMap<String, OwnedValue>;

struct Portal {
    bus: Connection,
    session: OwnedObjectPath,
    stream: u32,
    size: (f64, f64),
    stop_key: String,
    wheel_steps: i32,
    alive: Arc<AtomicBool>,
    /// The session of the stop key, which the desktop keeps apart from the one of the input.
    shortcuts: OwnedObjectPath,
    listener: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
}

fn token() -> String {
    format!("saint{}", uuid::Uuid::new_v4().simple())
}

/// The steps of one notch. KDE (seen in Plasma 6.3) scrolls a tenth of a notch for a step, and
/// turns the smooth scrolling of its portal the wrong way round.
fn wheel_steps(desktop: &str) -> i32 {
    if desktop.split(':').any(|name| name == "KDE") {
        10
    } else {
        1
    }
}

fn no_portal(detail: impl std::fmt::Display) -> Refusal {
    Refusal::new(
        "input_portal_unavailable",
        &format!("This Wayland desktop did not give Saint the pointer and the keyboard: {detail}. Nothing was sent."),
    )
}

fn no_stop_key() -> Refusal {
    Refusal::new(
        "input_monitor_unavailable",
        "This desktop gave Saint no key that stops an agent while it uses the pointer, so it may not use it. Controls with a ref still work. Nothing was sent.",
    )
}

/// One request to the portal, which answers with a signal.
async fn ask<B>(
    bus: &Connection,
    interface: &str,
    member: &str,
    token: &str,
    body: &B,
    wait: Duration,
) -> Result<Results, Refusal>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    let me = bus
        .unique_name()
        .map(ToString::to_string)
        .unwrap_or_default();
    let me = me.trim_start_matches(':').replace('.', "_");
    let path = format!("/org/freedesktop/portal/desktop/request/{me}/{token}");
    let heard = async {
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.portal.Request")?
            .member("Response")?
            .path(path)?
            .build()
            .to_owned();
        MessageStream::for_match_rule(rule, bus, Some(4)).await
    };
    let mut heard = heard.await.map_err(no_portal)?;
    let called = bus.call_method(Some(PORTAL), PORTAL_PATH, Some(interface), member, body);
    let answered = async {
        called.await?;
        match heard.next().await {
            Some(message) => message?.body().deserialize::<(u32, Results)>(),
            None => Err(zbus::Error::InvalidReply),
        }
    };
    match tokio::time::timeout(wait, answered).await {
        Err(_) => Err(no_portal("nobody answered in time")),
        Ok(Err(error)) => Err(no_portal(error)),
        Ok(Ok((0, results))) => Ok(results),
        Ok(Ok((1, _))) => Err(Refusal::new(
            "approval_denied",
            "The user did not let Saint use the pointer and the keyboard. Do not ask again. Nothing was sent.",
        )),
        Ok(Ok(_)) => Err(no_portal("the desktop ended the request")),
    }
}

async fn open_session(bus: &Connection, interface: &str) -> Result<OwnedObjectPath, Refusal> {
    let (request, session) = (token(), token());
    let options: Options = HashMap::from([
        ("handle_token", Variant::from(request.as_str())),
        ("session_handle_token", Variant::from(session.as_str())),
    ]);
    let results = ask(
        bus,
        interface,
        "CreateSession",
        &request,
        &(options,),
        ANSWER,
    )
    .await?;
    // The portal writes this path as plain text.
    let handle = results.get("session_handle").cloned().map(String::try_from);
    let handle = handle
        .and_then(Result::ok)
        .ok_or_else(|| no_portal("no session"))?;
    OwnedObjectPath::try_from(handle).map_err(no_portal)
}

async fn close_session(bus: &Connection, session: &OwnedObjectPath) {
    let closing = bus.call_method(Some(PORTAL), session.as_ref(), Some(SESSION), "Close", &());
    let _ = tokio::time::timeout(ANSWER, closing).await;
}

impl Portal {
    /// Asks the desktop for a stop key first, then for the pointer, the keyboard and one screen.
    async fn open(
        restore: &mut Option<String>,
        on_stop: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, Refusal> {
        let bus = Connection::session().await.map_err(no_portal)?;
        // Older portals have no such interface and learn the name another way.
        let named = (DESKTOP_ENTRY, Options::new());
        let registry = "org.freedesktop.host.portal.Registry";
        let _ = bus
            .call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(registry),
                "Register",
                &named,
            )
            .await;

        let shortcuts = open_session(&bus, SHORTCUTS)
            .await
            .map_err(|_| no_stop_key())?;
        let asked = async {
            let stop_key = Self::bind_stop_key(&bus, &shortcuts).await?;
            Ok((stop_key, open_session(&bus, REMOTE).await?))
        };
        let (stop_key, session) = match asked.await {
            Ok(asked) => asked,
            Err(refusal) => {
                close_session(&bus, &shortcuts).await;
                return Err(refusal);
            }
        };
        let opened = Self::start(&bus, &session, restore).await;
        let (stream, size) = match opened {
            Ok(opened) => opened,
            Err(refusal) => {
                close_session(&bus, &session).await;
                close_session(&bus, &shortcuts).await;
                return Err(refusal);
            }
        };
        let alive = Arc::new(AtomicBool::new(true));
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let portal = Self {
            bus,
            session,
            stream,
            size,
            stop_key,
            wheel_steps: wheel_steps(&desktop),
            alive,
            shortcuts,
            listener: std::sync::Mutex::default(),
        };
        if let Err(error) = portal.listen(on_stop).await {
            portal.close().await;
            return Err(no_portal(error));
        }
        Ok(portal)
    }

    /// Gives everything back. The key would otherwise stay taken until Saint quits: the desktop
    /// does not tell the listener about a session that Saint closed itself.
    async fn close(&self) {
        let listener = self
            .listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(listener) = listener {
            listener.abort();
        }
        if self.alive.swap(false, Ordering::SeqCst) {
            close_session(&self.bus, &self.session).await;
        }
        close_session(&self.bus, &self.shortcuts).await;
    }

    async fn bind_stop_key(bus: &Connection, session: &OwnedObjectPath) -> Result<String, Refusal> {
        let bound = async {
            let request = token();
            let shortcut: Options = HashMap::from([
                (
                    "description",
                    Variant::from("Stop the agent that uses this computer"),
                ),
                ("preferred_trigger", Variant::from(STOP_TRIGGER)),
            ]);
            let options: Options = HashMap::from([("handle_token", request.as_str().into())]);
            let body = (session.as_ref(), vec![(STOP_ID, shortcut)], "", options);
            ask(bus, SHORTCUTS, "BindShortcuts", &request, &body, CONSENT).await
        };
        let bound = bound.await.map_err(|_| no_stop_key())?;
        let shortcuts = bound.get("shortcuts").cloned();
        let shortcuts = shortcuts.and_then(|s| Vec::<(String, Results)>::try_from(s).ok());
        let keys = shortcuts
            .into_iter()
            .flatten()
            .find(|(id, _)| id == STOP_ID);
        let keys = keys.and_then(|(_, about)| about.get("trigger_description").cloned());
        let keys = keys.and_then(|keys| String::try_from(keys).ok());
        // The person can leave the shortcut without a key.
        keys.filter(|keys| !keys.trim().is_empty())
            .ok_or_else(no_stop_key)
    }

    async fn start(
        bus: &Connection,
        session: &OwnedObjectPath,
        restore: &mut Option<String>,
    ) -> Result<(u32, (f64, f64)), Refusal> {
        const KEYBOARD_AND_POINTER: u32 = 1 | 2;
        const MONITOR: u32 = 1;
        /// The answer holds until Saint is closed.
        const WHILE_RUNNING: u32 = 1;
        let request = token();
        let mut options: Options = HashMap::from([
            ("handle_token", request.as_str().into()),
            ("types", KEYBOARD_AND_POINTER.into()),
            ("persist_mode", WHILE_RUNNING.into()),
        ]);
        let known = restore.take();
        if let Some(known) = known.as_deref() {
            options.insert("restore_token", known.into());
        }
        let body = (session.as_ref(), options);
        ask(bus, REMOTE, "SelectDevices", &request, &body, ANSWER).await?;

        let request = token();
        let options: Options = HashMap::from([
            ("handle_token", request.as_str().into()),
            ("types", MONITOR.into()),
            ("multiple", false.into()),
        ]);
        let body = (session.as_ref(), options);
        ask(bus, CAST, "SelectSources", &request, &body, ANSWER).await?;

        let request = token();
        let options: Options = HashMap::from([("handle_token", request.as_str().into())]);
        let body = (session.as_ref(), "", options);
        let started = ask(bus, REMOTE, "Start", &request, &body, CONSENT).await?;
        let devices = started.get("devices").and_then(|d| u32::try_from(d).ok());
        if devices.unwrap_or(0) & KEYBOARD_AND_POINTER != KEYBOARD_AND_POINTER {
            return Err(no_portal("it allowed only a part of them"));
        }
        let again = started.get("restore_token").cloned();
        *restore = again.and_then(|token| String::try_from(token).ok());
        let streams = started.get("streams").cloned();
        let streams = streams.and_then(|s| Vec::<(u32, Results)>::try_from(s).ok());
        let screen = streams.into_iter().flatten().next();
        let size = screen.and_then(|(id, about)| {
            let size = about.get("size")?.clone();
            Some((id, <(i32, i32)>::try_from(size).ok()?))
        });
        let (id, (width, height)) = size.ok_or_else(|| no_portal("it named no screen"))?;
        Ok((id, (f64::from(width), f64::from(height))))
    }

    /// The stop key, and the desktop taking the pointer back, both stop the agent.
    async fn listen(&self, on_stop: Arc<dyn Fn() + Send + Sync>) -> zbus::Result<()> {
        let signal = || MatchRule::builder().msg_type(zbus::message::Type::Signal);
        let pressed = signal()
            .interface(SHORTCUTS)?
            .member("Activated")?
            .path(PORTAL_PATH)?
            .build()
            .to_owned();
        let closed = signal()
            .interface(SESSION)?
            .member("Closed")?
            .path(self.session.as_ref())?
            .build()
            .to_owned();
        let mut pressed = MessageStream::for_match_rule(pressed, &self.bus, Some(8)).await?;
        let mut closed = MessageStream::for_match_rule(closed, &self.bus, Some(2)).await?;
        let alive = Arc::clone(&self.alive);
        let listener = tokio::spawn(async move {
            loop {
                tokio::select! {
                    key = pressed.next() => {
                        if key.is_some() {
                            on_stop();
                            continue;
                        }
                    }
                    _ = closed.next() => {}
                }
                // Closed by Saint itself, there is nothing to stop.
                if alive.swap(false, Ordering::SeqCst) {
                    on_stop();
                }
                break;
            }
        });
        *self.listener.lock().unwrap_or_else(|e| e.into_inner()) = Some(listener.abort_handle());
        Ok(())
    }

    async fn notify<B>(&self, member: &str, body: &B) -> Result<(), String>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let sent = self
            .bus
            .call_method(Some(PORTAL), PORTAL_PATH, Some(REMOTE), member, body);
        match tokio::time::timeout(Duration::from_secs(3), sent).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("the desktop did not answer".to_string()),
        }
    }

    async fn send(&self, step: Step) -> Result<(), String> {
        let session: ObjectPath<'_> = self.session.as_ref();
        let options = Options::new();
        let press = |down: bool, held: Held| (u32::from(down), held);
        let (state, held) = match step {
            Step::Move(x, y) => {
                let (x, y) = (x * self.size.0, y * self.size.1);
                let body = (session, options, self.stream, x, y);
                return self.notify("NotifyPointerMotionAbsolute", &body).await;
            }
            Step::Wheel(x, y) => {
                let (axis, notches) = if x == 0 { (0u32, y) } else { (1u32, x) };
                let body = (session, options, axis, notches * self.wheel_steps);
                return self.notify("NotifyPointerAxisDiscrete", &body).await;
            }
            Step::Pause(_) | Step::Look => return Ok(()),
            Step::Down(held) => press(true, held),
            Step::Up(held) => press(false, held),
        };
        match held {
            Held::Key(keysym) => {
                let keysym = i32::try_from(keysym).map_err(failed)?;
                let body = (session, options, keysym, state);
                self.notify("NotifyKeyboardKeysym", &body).await
            }
            Held::Button(button) => {
                let code: i32 = match button {
                    Button::Left => 0x110,
                    Button::Right => 0x111,
                    Button::Middle => 0x112,
                };
                self.notify("NotifyPointerButton", &(session, options, code, state))
                    .await
            }
        }
    }
}

enum Route {
    XTest(Box<XTest>),
    Portal(Portal),
}

impl Route {
    fn works(&self) -> bool {
        match self {
            Self::XTest(_) => true,
            Self::Portal(portal) => portal.alive.load(Ordering::SeqCst),
        }
    }

    fn size(&self) -> (f64, f64) {
        match self {
            Self::XTest(route) => route.size,
            Self::Portal(portal) => portal.size,
        }
    }

    async fn send(&self, step: Step) -> Result<(), String> {
        match self {
            Self::XTest(route) => route.send(step),
            Self::Portal(portal) => portal.send(step).await,
        }
    }
}

pub(super) fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty())
}

#[derive(Default)]
struct Slot {
    route: Option<Route>,
    /// Lets the desktop skip its question while Saint runs.
    restore: Option<String>,
}

#[derive(Default)]
pub(super) struct RealInput {
    slot: tokio::sync::Mutex<Slot>,
}

impl RealInput {
    /// Gets the pointer and the keyboard, and the key that stops the agent under Wayland.
    pub async fn open(
        &self,
        on_stop: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Option<String>, Refusal> {
        let mut slot = self.slot.lock().await;
        if !slot.route.as_ref().is_some_and(Route::works) {
            if let Some(Route::Portal(portal)) = slot.route.take() {
                portal.close().await;
            }
            slot.route = Some(if is_wayland() {
                let mut restore = slot.restore.take();
                let opened = Portal::open(&mut restore, on_stop).await;
                slot.restore = restore;
                Route::Portal(opened?)
            } else {
                let opened = XTest::open();
                Route::XTest(Box::new(opened.map_err(|error| {
                    let text = format!(
                        "The X server does not accept input from Saint: {error}. Nothing was sent."
                    );
                    Refusal::new("input_unavailable", &text)
                })?))
            });
        }
        Ok(match &slot.route {
            Some(Route::Portal(portal)) => Some(portal.stop_key.clone()),
            _ => None,
        })
    }

    /// Sends the steps one after another until `epoch` moves away from `current`. `look` says
    /// whether the keyboard is still where the text belongs, and `screens` how many there are.
    pub async fn run(
        &self,
        plan: Plan,
        picture: Option<(f64, f64)>,
        mut epoch: watch::Receiver<u64>,
        current: u64,
        screens: usize,
        look: Look<'_>,
    ) -> Result<End, Refusal> {
        let slot = self.slot.lock().await;
        let route = slot.route.as_ref().filter(|route| route.works());
        let route = route.ok_or_else(|| no_portal("it took them back"))?;
        let moves = plan.0.iter().any(|step| matches!(step, Step::Move(..)));
        if let Some((width, height)) = picture.filter(|_| moves) {
            // With several screens the picture may show another one than the input goes to, and
            // nothing tells two screens of one shape apart.
            let (own_width, own_height) = route.size();
            let unsure = screens > 1 && matches!(route, Route::Portal(_));
            if unsure || (width / height - own_width / own_height).abs() > 0.02 {
                return Err(Refusal::new(
                    "screen_mismatch",
                    "The picture may show another screen than the one the pointer may use, so places cannot be told. Use controls with a ref. Nothing was sent.",
                ));
            }
        }
        let (mut held, mut sent) = (Vec::new(), false);
        let mut end = End::Done;
        for step in plan.0 {
            if *epoch.borrow_and_update() != current || !route.works() {
                end = End::Stopped(sent);
                break;
            }
            if let Step::Pause(time) = step {
                let stopped = epoch.wait_for(|now| *now != current);
                let _ = tokio::time::timeout(time, stopped).await;
                continue;
            }
            if step == Step::Look {
                if let Err(refusal) = look().await {
                    end = End::Moved(refusal.message.replace(" Nothing was sent.", ""));
                    break;
                }
                continue;
            }
            // Written down first: a press whose answer is lost may still have arrived.
            match step {
                Step::Down(key) => held.push(key),
                Step::Up(key) => held.retain(|other| *other != key),
                _ => {}
            }
            sent = true;
            if let Err(error) = route.send(step).await {
                if let Step::Up(key) = step {
                    held.push(key);
                }
                end = End::Failed(error);
                break;
            }
        }
        for key in held.into_iter().rev() {
            if let Err(error) = route.send(Step::Up(key)).await {
                end = End::Failed(format!("a key or button may still be down: {error}"));
            }
        }
        Ok(end)
    }

    /// Gives the pointer and the keyboard back.
    pub async fn close(&self) {
        let route = self.slot.lock().await.route.take();
        if let Some(Route::Portal(portal)) = route {
            portal.close().await;
        }
    }
}

pub(super) fn sent(stop_key: Option<String>) -> Value {
    let mut answer = json!({
        "effect": "dispatched-unknown",
        "message": "The input was sent. Look at the desktop to see what it did.",
    });
    if let Some(stop_key) = stop_key {
        answer["stop_key"] = json!(stop_key);
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(name: &str, args: Value) -> Result<Vec<Step>, &'static str> {
        let picture = Some((1000.0, 500.0));
        let plan = Plan::new(name, args.as_object().unwrap(), picture);
        plan.map(|plan| plan.0).map_err(|refusal| refusal.code)
    }

    /// What is still down after the steps.
    fn left_down(steps: &[Step]) -> usize {
        let count = |wanted: fn(&Step) -> bool| steps.iter().filter(|step| wanted(step)).count();
        count(|s| matches!(s, Step::Down(_))) - count(|s| matches!(s, Step::Up(_)))
    }

    #[test]
    fn a_place_is_a_part_of_the_picture_and_must_lie_in_it() {
        let steps = plan("click", json!({ "x": 500, "y": 125, "count": 2 })).unwrap();
        assert_eq!(steps[0], Step::Move(0.5, 0.25));
        let presses = steps.iter().filter(|s| matches!(s, Step::Down(_))).count();
        assert_eq!((presses, left_down(&steps)), (2, 0));
        assert_eq!(
            plan("click", json!({ "x": 1000, "y": 1 })),
            Err("invalid_arguments")
        );
        assert_eq!(plan("click", json!({ "x": 1 })), Err("invalid_arguments"));
        let unseen = Plan::new(
            "click",
            json!({ "x": 1, "y": 1 }).as_object().unwrap(),
            None,
        );
        assert_eq!(unseen.err().unwrap().code, "screen_not_seen");
    }

    #[test]
    fn a_shortcut_holds_its_modifiers_around_the_key() {
        let steps = plan(
            "press_key",
            json!({ "key": "S", "modifiers": ["ctrl", "shift"] }),
        );
        let keys: Vec<Step> = steps.unwrap();
        let keys: Vec<&Step> = keys
            .iter()
            .filter(|s| !matches!(s, Step::Pause(_)))
            .collect();
        let (ctrl, shift, s) = (Held::Key(0xffe3), Held::Key(0xffe1), Held::Key(0x73));
        let wanted = [
            Step::Down(ctrl),
            Step::Down(shift),
            Step::Down(s),
            Step::Up(s),
            Step::Up(shift),
            Step::Up(ctrl),
        ];
        assert_eq!(keys, wanted.iter().collect::<Vec<_>>());
        let console = json!({ "key": "F1", "modifiers": ["ctrl", "alt"] });
        assert_eq!(plan("press_key", console), Err("invalid_arguments"));
        assert_eq!(
            plan("press_key", json!({ "key": "F13" })),
            Err("invalid_arguments")
        );
        assert_eq!(keysym("F5"), Some(0xffc2));
        assert!(is_escape(json!({ "key": "Esc" }).as_object().unwrap()));
    }

    #[test]
    fn only_letters_of_every_keyboard_are_typed() {
        let steps = plan("type_text", json!({ "text": "Hi!\n" })).unwrap();
        assert_eq!(left_down(&steps), 0);
        assert_eq!(steps.len(), 12);
        // It looks again after some letters, and after Enter before anything else is typed.
        let looks = |text: &str| {
            let steps = plan("type_text", json!({ "text": text })).unwrap();
            let typed = |to: usize| {
                steps[..to]
                    .iter()
                    .filter(|s| matches!(s, Step::Down(_)))
                    .count()
            };
            let at = steps.iter().enumerate().filter(|(_, s)| **s == Step::Look);
            at.map(|(at, _)| typed(at)).collect::<Vec<_>>()
        };
        assert_eq!(looks(&"a".repeat(25)), [10, 20]);
        assert_eq!(looks("ab\ncd\n"), [3]);
        assert_eq!(
            plan("type_text", json!({ "text": "me\tsecret" })),
            Err("invalid_arguments")
        );
        assert_eq!(
            plan("type_text", json!({ "text": "ạ" })),
            Err("character_not_on_keyboard")
        );
        assert_eq!(
            plan("type_text", json!({ "text": "" })),
            Err("invalid_arguments")
        );
        assert_eq!(
            left_down(
                &plan(
                    "drag",
                    json!({ "from_x": 1, "from_y": 1, "to_x": 9, "to_y": 9 })
                )
                .unwrap()
            ),
            0
        );
    }
}
