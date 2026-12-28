//! Acting on the desktop: opening apps, pressing, filling, typing, scrolling and dragging.
//!
//! On macOS and Windows the driver sends input to one window in the background, by the ref of a
//! control or by a place in the last picture of that window. On Linux a control acts by its ref;
//! everything else there takes the person's own pointer or keyboard, which they allow per turn,
//! and places are pixels of the last picture of the whole screen.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{text_result, wrong, Desktop, Done, Failure, Target, MAX_IMAGE_SIDE};
use crate::computer::ActionError;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Os {
    Linux,
    Mac,
    Windows,
}

pub(super) const OS: Os = if cfg!(target_os = "macos") {
    Os::Mac
} else if cfg!(windows) {
    Os::Windows
} else {
    Os::Linux
};

const OPENS_WITHIN: Duration = Duration::from_secs(10);
const OPEN_POLL: Duration = Duration::from_millis(400);

/// Apps whose windows are the user's to answer, and shells, which would go around the approvals
/// of the agent's own shell. Linux tells them apart in the desktop app.
const PROTECTED_APPS: &[&str] = &[
    "saint",
    "saint hyper agent",
    "securityagent",
    "coreautha",
    "coreservicesuiagent",
    "universalaccessauthwarn",
    "usernotificationcenter",
    "consent",
    "credentialuibroker",
    "logonui",
    "keychain access",
    "passwords",
];
const SHELLS: &[&str] = &[
    "bash",
    "cmd",
    "command prompt",
    "conhost",
    "iterm",
    "iterm2",
    "openconsole",
    "powershell",
    "powershell_ise",
    "pwsh",
    "terminal",
    "windows powershell",
    "windows terminal",
    "windowsterminal",
    "wsl",
    "wt",
];

pub(super) fn is_input_tool(name: &str) -> bool {
    matches!(
        name,
        "computer_click"
            | "computer_set_value"
            | "computer_type_text"
            | "computer_press_key"
            | "computer_scroll"
            | "computer_drag"
    )
}

/// Whether the call takes the person's own pointer or keyboard.
pub(super) fn is_real_input(os: Os, name: &str, args: &Value) -> bool {
    let shortcut = args["modifiers"].as_array().is_some_and(|m| !m.is_empty());
    match (os, name) {
        (Os::Linux, "computer_click") => args["ref"].is_null(),
        (
            Os::Linux,
            "computer_type_text" | "computer_press_key" | "computer_scroll" | "computer_drag",
        ) => true,
        // Windows takes a shortcut only from its own input queue.
        (Os::Windows, "computer_press_key") => shortcut,
        _ => false,
    }
}

fn unusable(message: impl Into<String>) -> Failure {
    ActionError::not_sent("invalid_arguments", message).into()
}

/// The driver's name of a key. It would take an unknown name for its first letter.
fn key_name(os: Os, key: &str) -> Option<String> {
    let mut letters = key.chars();
    if let (Some(letter), None) = (letters.next(), letters.next()) {
        return match letter {
            ' ' => Some("space".to_string()),
            '!'..='~' => Some(key.to_string()),
            _ => None,
        };
    }
    let key = key.to_ascii_lowercase();
    let number = key.strip_prefix('f').and_then(|n| n.parse::<u8>().ok());
    if let Some(number) = number {
        return (1..=12).contains(&number).then(|| format!("f{number}"));
    }
    let name = match key.as_str() {
        "enter" | "return" => "return",
        "arrowup" | "up" => "up",
        "arrowdown" | "down" => "down",
        "arrowleft" | "left" => "left",
        "arrowright" | "right" => "right",
        "escape" | "esc" => "escape",
        // A Mac calls the key that deletes backwards "delete".
        "delete" if os == Os::Mac => "forward_delete",
        "insert" if os == Os::Mac => return None,
        "tab" | "space" | "backspace" | "delete" | "insert" | "home" | "end" | "pageup"
        | "pagedown" => return Some(key),
        _ => return None,
    };
    Some(name.to_string())
}

fn modifier_name(os: Os, name: &str) -> &str {
    match (os, name) {
        (Os::Mac, "meta") => "cmd",
        (Os::Mac, "alt") => "option",
        (Os::Windows, "meta") => "win",
        _ => name,
    }
}

/// The driver's tool and arguments, without the window and in pixels of the picture the agent saw.
fn request(os: Os, name: &str, args: &Value) -> Result<(&'static str, Value), Failure> {
    let given = |key: &str| !args[key].is_null();
    let real = is_real_input(os, name, args);
    let (by_ref, placed) = (given("ref"), given("x") || given("y"));
    if matches!(name, "computer_click" | "computer_scroll") {
        if by_ref == placed {
            return Err(unusable("Pass either ref, or x and y."));
        }
        if placed && !(given("x") && given("y")) {
            return Err(unusable("A place needs both x and y."));
        }
    }
    if os == Os::Linux {
        if by_ref && matches!(name, "computer_scroll" | "computer_type_text") {
            return Err(unusable(
                "On Linux this works at a place or in the focused field, not by ref. computer_set_value fills a field by ref.",
            ));
        }
        let on_screen =
            real && matches!(name, "computer_click" | "computer_scroll") || name == "computer_drag";
        if on_screen && given("window_id") {
            return Err(unusable(
                "On Linux a place is a pixel of the last picture of the whole screen (computer_get_state with include_screenshot:true and no window_id), not of one window. Leave window_id out.",
            ));
        }
        let plain = args["button"].as_str().map_or(true, |b| b == "left")
            && args["count"].as_u64().map_or(true, |count| count == 1);
        if name == "computer_click" && by_ref && !plain {
            return Err(unusable(
                "A control pressed by ref takes one plain press. Pass x and y for another button or a double click.",
            ));
        }
    }

    let mut request = json!({});
    let copied = [
        "x",
        "y",
        "from_x",
        "from_y",
        "to_x",
        "to_y",
        "button",
        "count",
        "direction",
        "amount",
        "text",
        "value",
    ];
    for key in copied.into_iter().filter(|key| given(key)) {
        request[key] = args[key].clone();
    }
    if by_ref {
        let key = if os == Os::Linux {
            "ref"
        } else {
            "element_token"
        };
        request[key] = args["ref"].clone();
    }
    let mut tool = match name {
        "computer_click" => "click",
        "computer_set_value" => "set_value",
        "computer_type_text" => "type_text",
        "computer_press_key" => "press_key",
        "computer_scroll" => "scroll",
        _ => "drag",
    };
    if name == "computer_press_key" {
        let modifiers = args["modifiers"].as_array().into_iter().flatten();
        let modifiers: Vec<&str> = modifiers.filter_map(Value::as_str).collect();
        let key = key_name(os, args["key"].as_str().unwrap_or_default());
        let key = key.ok_or_else(|| unusable("There is no such key on this computer."))?;
        // Shortcuts name a letter, not its capital.
        let key = if modifiers.is_empty() {
            key
        } else {
            key.to_ascii_lowercase()
        };
        let modifiers: Vec<&str> = modifiers.iter().map(|m| modifier_name(os, m)).collect();
        if os == Os::Windows && !modifiers.is_empty() {
            tool = "hotkey";
            let keys: Vec<&str> = modifiers.into_iter().chain([key.as_str()]).collect();
            request["keys"] = json!(keys);
        } else {
            request["key"] = json!(key);
            if !modifiers.is_empty() {
                request["modifiers"] = json!(modifiers);
            }
        }
    }
    if os == Os::Linux && real {
        request["scope"] = json!("desktop");
    } else if os != Os::Linux && tool != "set_value" {
        request["delivery_mode"] = json!("background");
    }
    Ok((tool, request))
}

/// Whether an app is the user's own or a shell, off Linux.
fn app_refusal(app: &str) -> Option<ActionError> {
    let app = app.trim().to_lowercase();
    let name = app.strip_suffix(".exe").or(app.strip_suffix(".app"));
    let name = name.unwrap_or(&app);
    let (code, message) = if PROTECTED_APPS.contains(&name) {
        (
            "protected_window",
            "Saint's own windows and the system's password and permission prompts are the user's to answer. Hand this step back to the user.",
        )
    } else if SHELLS.contains(&name) {
        (
            "shell_not_allowed",
            "Computer does not work in a terminal: its commands would go around the user's approvals. Use your own shell tool.",
        )
    } else {
        return None;
    };
    Some(ActionError::not_sent(code, message))
}

impl Desktop<'_> {
    /// Turns places in the picture the agent saw into places in the driver's last picture, which
    /// the preview or a zoom may have taken in another size since.
    async fn fit_places(&self, target: &Target, request: &mut Value) -> Result<(), Failure> {
        const PLACES: [(&str, usize); 6] = [
            ("x", 0),
            ("y", 1),
            ("from_x", 0),
            ("from_y", 1),
            ("to_x", 0),
            ("to_y", 1),
        ];
        if PLACES.iter().all(|(key, _)| request[*key].is_null()) {
            return Ok(());
        }
        let id = target.id().as_str().unwrap_or_default();
        let seen = self.seen_picture(id).ok_or_else(|| {
            ActionError::not_sent(
                "window_not_seen",
                "Places are pixels of a picture of this window. Take one first with computer_screenshot({window_id}). No input was sent.",
            )
        })?;
        for (key, side) in PLACES {
            let Some(at) = request[key].as_f64() else {
                continue;
            };
            if !(0.0..seen[side]).contains(&at) {
                return Err(unusable(format!(
                    "The place lies outside the last picture of the window, which is {}x{}.",
                    seen[0], seen[1]
                )));
            }
        }
        let (now, _) = self.capture(target, MAX_IMAGE_SIDE).await?;
        let side = |key: &str| now[key].as_f64().unwrap_or(0.0);
        let now = [side("width"), side("height")];
        let scale = [now[0] / seen[0], now[1] / seen[1]];
        // Rounding moves a side by a pixel at most.
        if (scale[0] - scale[1]).abs() * seen[0].max(seen[1]) > 3.0 * scale[0].max(1.0) {
            return Err(ActionError::not_sent(
                "window_changed",
                "The window has another size than in the picture you saw. Take a new one with computer_screenshot({window_id}). No input was sent.",
            )
            .into());
        }
        for (key, side) in PLACES {
            if let Some(at) = request[key].as_f64() {
                request[key] = json!(at * scale[side]);
            }
        }
        Ok(())
    }
}

/// Presses, fills, types, scrolls or drags.
pub(super) async fn act(desktop: &Desktop<'_>, name: &str, args: &Value) -> Result<Done, Failure> {
    let (tool, mut request) = request(OS, name, args)?;
    let window_id = args["window_id"].as_str();
    let on_screen = request["scope"] == "desktop" && !matches!(tool, "type_text" | "press_key");
    if !on_screen {
        let id = window_id
            .ok_or_else(|| unusable("Pass the window_id that computer_list_windows returned."))?;
        let target = desktop.target(id).await?;
        if OS != Os::Linux {
            let app = target.window["appName"].as_str().unwrap_or_default();
            if let Some(refusal) = app_refusal(app) {
                return Err(refusal.into());
            }
            desktop.fit_places(&target, &mut request).await?;
        }
        request["pid"] = target.window["pid"].clone();
        request["window_id"] = json!(target.native);
    }
    let result = desktop.run(tool, request, true).await?;
    Ok(finished(&result["structuredContent"], json!({})))
}

fn finished(data: &Value, mut payload: Value) -> Done {
    // The drivers of macOS and Windows call it "confirmed" when they read the change back.
    let proven = matches!(data["effect"].as_str(), Some("verified" | "confirmed"));
    let effect = if proven {
        "verified"
    } else {
        "dispatched-unknown"
    };
    payload["effect"] = json!(effect);
    for key in ["selected", "message", "stop_key"] {
        if !data[key].is_null() {
            payload[key] = data[key].clone();
        }
    }
    let mut done = Done::new(text_result(&payload));
    done.effect = effect;
    done
}

/// Opens an app and waits for its window.
pub(super) async fn launch(desktop: &Desktop<'_>, args: &Value) -> Result<Done, Failure> {
    let app = args["app"].as_str().unwrap_or_default().trim();
    if app.is_empty() {
        return Err(wrong("Name the app to open."));
    }
    let request = if OS == Os::Linux {
        json!({ "app": app })
    } else {
        // Windows would run a path or an address it is given as a name.
        if app.contains(['/', '\\', ':', '"', '%']) {
            return Err(unusable(
                "Name an installed app as the user sees it, not a path or an address.",
            ));
        }
        if let Some(refusal) = app_refusal(app) {
            return Err(refusal.into());
        }
        json!({ "name": app })
    };
    let before = desktop.windows().await?;
    let known = |window: &Value| before.iter().any(|other| other["id"] == window["id"]);
    let result = desktop.run("launch_app", request, true).await?;
    let started = Instant::now();
    let opened = loop {
        // Whatever fails now, the app was started.
        let windows = desktop.windows().await.unwrap_or_default();
        let opened: Vec<Value> = windows.into_iter().filter(|w| !known(w)).collect();
        if !opened.is_empty() || started.elapsed() >= OPENS_WITHIN {
            break opened;
        }
        tokio::time::sleep(OPEN_POLL).await;
    };
    let data = &result["structuredContent"];
    let mut payload = json!({ "windows": opened });
    if payload["windows"] == json!([]) {
        payload["note"] = json!("No new window appeared in 10 seconds. The app may be slow, may have used a window that was already open, or may offer no accessibility. List the windows before you open it again.");
    }
    for key in ["app", "name"] {
        if data[key].is_string() {
            payload["app"] = data[key].clone();
            break;
        }
    }
    Ok(finished(data, payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(os: Os, name: &str, args: Value) -> (&'static str, Value) {
        request(os, name, &args).ok().unwrap()
    }

    fn refused(os: Os, name: &str, args: Value) -> bool {
        request(os, name, &args).is_err()
    }

    #[test]
    fn each_system_gets_its_own_arguments() {
        let by_ref = json!({ "window_id": "cua:1:2", "ref": "r1" });
        let (tool, sent) = asked(Os::Linux, "computer_click", by_ref.clone());
        assert_eq!((tool, sent), ("click", json!({ "ref": "r1" })));
        let (_, sent) = asked(Os::Mac, "computer_click", by_ref);
        assert_eq!(
            sent,
            json!({ "element_token": "r1", "delivery_mode": "background" })
        );
        let (_, sent) = asked(Os::Linux, "computer_click", json!({ "x": 1, "y": 2 }));
        assert_eq!(sent, json!({ "x": 1, "y": 2, "scope": "desktop" }));
        let filled = json!({ "ref": "r1", "value": "a" });
        let (_, sent) = asked(Os::Windows, "computer_set_value", filled);
        assert_eq!(sent, json!({ "element_token": "r1", "value": "a" }));

        let save = json!({ "key": "S", "modifiers": ["meta"] });
        let (tool, sent) = asked(Os::Mac, "computer_press_key", save.clone());
        assert_eq!((tool, &sent["key"]), ("press_key", &json!("s")));
        assert_eq!(sent["modifiers"], json!(["cmd"]));
        let (tool, sent) = asked(Os::Windows, "computer_press_key", save.clone());
        assert_eq!((tool, &sent["keys"]), ("hotkey", &json!(["win", "s"])));
        let (tool, sent) = asked(Os::Linux, "computer_press_key", save);
        assert_eq!((tool, &sent["scope"]), ("press_key", &json!("desktop")));
        let (_, sent) = asked(Os::Mac, "computer_press_key", json!({ "key": "Delete" }));
        assert_eq!(sent["key"], "forward_delete");
    }

    #[test]
    fn unclear_targets_and_keys_are_refused() {
        for args in [
            json!({}),
            json!({ "x": 1 }),
            json!({ "ref": "a", "x": 1, "y": 1 }),
        ] {
            assert!(refused(Os::Mac, "computer_click", args.clone()), "{args}");
        }
        let in_window = json!({ "window_id": "cua:1:2", "x": 1, "y": 1 });
        assert!(refused(Os::Linux, "computer_click", in_window.clone()));
        assert!(!refused(Os::Windows, "computer_click", in_window));
        let twice = json!({ "ref": "a", "count": 2 });
        assert!(refused(Os::Linux, "computer_click", twice.clone()));
        assert!(!refused(Os::Mac, "computer_click", twice));
        for key in ["F13", "ạ", "nosuchkey", ""] {
            assert!(refused(
                Os::Windows,
                "computer_press_key",
                json!({ "key": key })
            ));
        }
    }

    #[test]
    fn only_the_persons_own_pointer_and_keyboard_need_the_stronger_yes() {
        let real = |os, name, args: Value| is_real_input(os, name, &args);
        assert!(!real(Os::Linux, "computer_click", json!({ "ref": "a" })));
        assert!(real(Os::Linux, "computer_click", json!({ "x": 1, "y": 1 })));
        assert!(real(Os::Linux, "computer_type_text", json!({})));
        assert!(!real(Os::Linux, "computer_set_value", json!({})));
        let shortcut = json!({ "key": "s", "modifiers": ["ctrl"] });
        assert!(real(Os::Windows, "computer_press_key", shortcut.clone()));
        assert!(!real(Os::Mac, "computer_press_key", shortcut));
        assert!(!real(
            Os::Windows,
            "computer_press_key",
            json!({ "key": "s" })
        ));
    }

    #[test]
    fn prompts_and_shells_are_left_alone() {
        let code = |app| app_refusal(app).map(|refusal| refusal.code);
        assert_eq!(code("SecurityAgent").as_deref(), Some("protected_window"));
        assert_eq!(code("consent.exe").as_deref(), Some("protected_window"));
        assert_eq!(code("Terminal").as_deref(), Some("shell_not_allowed"));
        assert_eq!(code("iTerm.app").as_deref(), Some("shell_not_allowed"));
        assert_eq!(code("PowerShell.exe").as_deref(), Some("shell_not_allowed"));
        assert_eq!(code("Notes"), None);
    }
}
