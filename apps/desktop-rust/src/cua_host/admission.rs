// FILE: cua_host/admission.rs
// Purpose: Decides which computer driver calls may be dispatched, and builds the refusals.
// Layer: Desktop Computer-Use host.

use serde_json::{json, Map, Value};

use super::escape_monitor::{MonitorState, WAYLAND_SESSION};

const OBSERVE_AGAIN_HINT: &str = "After physical input stops, observe a usable window of the affected app with computer_get_state and its exact window_id. Do not replay an uncertain action.";

const READ_TOOLS: &[&str] = &[
    "check_permissions",
    "check_input_ready",
    "list_windows",
    "list_spaces",
    "list_apps",
    "get_window_state",
    "get_screen_size",
    "get_desktop_state",
    "get_accessibility_tree",
    "get_agent_cursor_state",
    "get_cursor_position",
    "verify_state",
    "wait_for_settle",
    "zoom",
];

const ACTION_TOOLS: &[&str] = &[
    "click",
    "move_cursor",
    "drag",
    "scroll",
    "type_text",
    "press_key",
    "hotkey",
    "set_value",
    "select_text",
    "clipboard_read",
    "clipboard_write",
    "launch_app",
    "bring_to_front",
    "invoke_menu",
    "set_window_frame",
    "set_window_minimized",
    "set_app_visibility",
    "kill_app",
];

const BROWSER_TOOLS: &[&str] = &[
    "get_browser_state",
    "browser_prepare",
    "browser_navigate",
    "browser_click",
    "browser_type",
    "browser_dialog",
    "browser_set_input_files",
    "browser_download",
    "browser_pointer",
];

pub(super) fn is_read_tool(name: &str) -> bool {
    READ_TOOLS.contains(&name)
}

pub(super) fn is_action_tool(name: &str) -> bool {
    ACTION_TOOLS.contains(&name)
}

/// Tools that press, type or move something in an app.
pub(super) fn is_input_tool(name: &str) -> bool {
    matches!(
        name,
        "click" | "drag" | "scroll" | "type_text" | "press_key" | "hotkey" | "set_value"
    )
}

pub(super) fn is_browser_tool(name: &str) -> bool {
    BROWSER_TOOLS.contains(&name)
}

pub(super) fn is_browser_mutation(name: &str) -> bool {
    is_browser_tool(name) && name != "get_browser_state"
}

/// The driver tools the host forwards at all; any other name is refused.
pub(super) fn is_known_tool(name: &str) -> bool {
    is_read_tool(name) || is_action_tool(name) || is_browser_tool(name)
}

fn is_unset(args: &Map<String, Value>, key: &str) -> bool {
    args.get(key).map_or(true, Value::is_null)
}

/// Browser calls that look at an endpoint without changing a browser or a profile.
pub(super) fn browser_call_is_read_only(name: &str, args: &Map<String, Value>) -> bool {
    match name {
        "get_browser_state" => true,
        "browser_dialog" => args.get("action").and_then(Value::as_str) == Some("inspect"),
        "browser_prepare" => {
            matches!(args.get("allow_launch"), None | Some(Value::Bool(false)))
                && is_unset(args, "strategy")
        }
        _ => false,
    }
}

/// An isolated browser of the driver's own can be set up while older targets stay paused.
pub(super) fn is_isolated_browser_setup(name: &str, args: &Map<String, Value>) -> bool {
    name == "browser_prepare"
        && args.get("allow_launch").and_then(Value::as_bool) == Some(true)
        && ["pid", "window_id", "target_id", "strategy"]
            .iter()
            .all(|key| !args.contains_key(*key))
        && matches!(
            args.get("profile")
                .and_then(|profile| profile.get("mode"))
                .and_then(Value::as_str),
            Some("isolated_new" | "isolated_named")
        )
}

/// A deliberate refusal: the request was understood and nothing was sent to the driver.
pub(super) struct Refusal {
    pub code: &'static str,
    pub message: String,
    pub extra: Map<String, Value>,
}

impl Refusal {
    pub fn new(code: &'static str, message: &str) -> Self {
        Self {
            code,
            message: message.to_string(),
            extra: Map::new(),
        }
    }

    pub fn tool_result(self) -> Value {
        let mut structured = Map::new();
        structured.insert("effect".into(), json!("refused"));
        structured.insert("code".into(), json!(self.code));
        structured.insert("message".into(), json!(self.message));
        structured.extend(self.extra);
        json!({
            "isError": true,
            "content": [{ "type": "text", "text": self.message }],
            "structuredContent": structured,
        })
    }
}

pub(super) fn self_target_refusal(browser: bool) -> Refusal {
    if !browser {
        return Refusal::new(
            "protected_window",
            "Saint's own windows are the user's to answer. Hand this step back to the user. Nothing was sent.",
        );
    }
    Refusal::new(
        "browser_self_target",
        "Computer browser calls may never target this application's own processes; the integrated browser is a separate surface.",
    )
}

pub(super) fn paused_refusal(desktop_unavailable: bool) -> Refusal {
    let mut refusal = Refusal::new(
        "computer_input_paused",
        if desktop_unavailable {
            "Computer input is paused because the desktop is locked, asleep or inactive. Return to the desktop, then read fresh state before continuing."
        } else {
            "Computer input was interrupted or the user changed the controlled window. Read fresh computer state and inspect it before continuing; do not replay an uncertain action."
        },
    );
    refusal.extra.insert("layer".into(), json!("driver-host"));
    refusal
        .extra
        .insert("requery_hint".into(), json!(OBSERVE_AGAIN_HINT));
    refusal
}

pub(super) fn interrupted_refusal(wait_seconds: f64) -> Refusal {
    let mut refusal = Refusal::new(
        "computer_input_paused",
        "Computer input was interrupted by physical input. Wait for the user to finish, then read fresh computer state before continuing. Do not replay an uncertain action.",
    );
    refusal.extra.insert("layer".into(), json!("driver-host"));
    refusal
        .extra
        .insert("wait_seconds".into(), json!(wait_seconds.max(0.0)));
    refusal.extra.insert(
        "requery_hint".into(),
        json!("Wait, then observe the affected target before deciding the next action. Waiting alone does not resume input."),
    );
    refusal
}

pub(super) fn input_monitor_refusal(monitor_error: &str) -> Refusal {
    let mut refusal = Refusal::new(
        "input_monitor_unavailable",
        "A working global Escape stop is unavailable in this Linux desktop session. Computer browser actions remain paused; browser observation is still available.",
    );
    refusal
        .extra
        .insert("input_monitor_error".into(), json!(monitor_error));
    refusal
}

/// Why nothing may be typed or clicked now: Escape would not stop it.
pub(super) fn stop_key_refusal(problem: &str) -> Refusal {
    let message = if problem == "input_monitoring_required" {
        "The user could not stop you with Escape: macOS has not given Saint the Input Monitoring permission. Ask the user to allow Saint in System Settings, Privacy & Security, Input Monitoring. Nothing was sent; reading the desktop still works."
    } else {
        "The user could not stop you with Escape in this session, so nothing may be clicked or typed. Nothing was sent; reading the desktop still works."
    };
    let mut refusal = Refusal::new("input_monitor_unavailable", message);
    let problem = json!(problem);
    refusal.extra.insert("input_monitor_error".into(), problem);
    refusal
}

/// An action on a control that a window read named. The app carries it out itself, without the
/// pointer or the keyboard. Only the Linux host can do this, and it never reaches the driver.
pub(super) fn is_control_action(name: &str, args: &Map<String, Value>) -> bool {
    matches!(name, "click" | "set_value") && args.contains_key("ref")
}

pub(super) fn control_action_refusal() -> Refusal {
    Refusal::new(
        "unsupported_platform",
        "Pressing and filling controls by ref is available only on Linux in this version. Nothing was sent.",
    )
}

/// Whether the user can stop an agent that works in a browser: with Escape, or under Wayland,
/// where no app can listen for a key of the whole desktop, with the Stop button of the chat. The
/// browser is the driver's own and has no window, so nothing of the user is in its way.
pub(super) fn browser_stop_problem(state: MonitorState) -> Option<&'static str> {
    match state {
        MonitorState::Ready | MonitorState::Unavailable(WAYLAND_SESSION) => None,
        MonitorState::Unavailable(problem) => Some(problem),
    }
}

/// What the Linux driver must not be asked to do.
///
/// Its background keyboard paths can take the focus, its menu calls activate a
/// window and its desktop input moves the person's own pointer, and none of
/// them confirms that input was released when Computer is stopped. Those
/// routes stay closed even when the caller asks for the foreground. Changes in
/// a browser open only for the driver's own headless browsers, and only when
/// the running driver reported that it can cancel browser input.
pub(super) fn linux_refusal(
    name: &str,
    args: &Map<String, Value>,
    foreground: bool,
    browser_input_control: bool,
) -> Option<Refusal> {
    if is_browser_tool(name) {
        return linux_browser_refusal(name, args, foreground, browser_input_control);
    }
    // The host opens apps itself; the driver is not asked.
    if !is_action_tool(name)
        || is_control_action(name, args)
        || name == "launch_app"
        || is_real_input(name, args, foreground)
    {
        return None;
    }
    if matches!(
        name,
        "select_text" | "set_window_minimized" | "set_app_visibility"
    ) {
        return Some(Refusal::new(
            "unsupported_linux_operation",
            "This native operation is not implemented by the Linux driver. Observe the current window and use an available route.",
        ));
    }
    if name == "set_value"
        || args.get("semantic_only").and_then(Value::as_bool) == Some(true)
        || args.contains_key("element_token")
        || args.contains_key("element_index")
    {
        return Some(Refusal::new(
            "linux_semantic_target_unproven",
            "This Linux route does not prove the observed element's exact window/object identity. Native pointer and keyboard input are also unavailable until cancellation cleanup is supported. Use observation or an existing debuggable browser when appropriate.",
        ));
    }
    let overlay_cursor = name == "move_cursor"
        && matches!(
            args.get("scope").map(Value::as_str),
            None | Some(Some("window"))
        );
    if matches!(name, "clipboard_read" | "clipboard_write" | "kill_app") || overlay_cursor {
        return None;
    }
    if matches!(name, "bring_to_front" | "set_window_frame" | "invoke_menu") {
        return Some(Refusal::new(
            "linux_input_cleanup_unavailable",
            "This Linux driver cannot stop an in-flight native window operation reliably. Invoking menus, activating windows, and changing window frames are unavailable until native cancellation checkpoints are supported, even with foreground consent. No action was dispatched.",
        ));
    }
    Some(if foreground {
        Refusal::new(
            "linux_input_cleanup_unavailable",
            "This Linux driver cannot acknowledge release of native input when Computer is stopped. Native pointer and keyboard input are unavailable until cancellation cleanup is supported; no input was sent.",
        )
    } else {
        Refusal::new(
            "linux_background_unavailable",
            "This Linux native route cannot guarantee background input without moving desktop focus or the human pointer. Foreground input is also unavailable until cancellation cleanup is supported. No input was sent; use observation or an existing debuggable browser when appropriate.",
        )
    })
}

/// Input through the person's own pointer or keyboard, which the caller asked them about.
pub(super) fn is_real_input(name: &str, args: &Map<String, Value>, foreground: bool) -> bool {
    foreground
        && args.get("scope").and_then(Value::as_str) == Some("desktop")
        && matches!(
            name,
            "click" | "drag" | "scroll" | "type_text" | "press_key"
        )
}

fn linux_browser_refusal(
    name: &str,
    args: &Map<String, Value>,
    foreground: bool,
    browser_input_control: bool,
) -> Option<Refusal> {
    let prepare = name == "browser_prepare";
    let windowed = args.get("windowed").and_then(Value::as_bool) == Some(true);
    if browser_call_is_read_only(name, args) && (!prepare || !browser_input_control) {
        return None;
    }
    if !browser_input_control {
        let launches = args.get("allow_launch").and_then(Value::as_bool) == Some(true);
        return Some(if prepare && launches && !windowed {
            Refusal::new(
                "linux_headless_browser_unavailable",
                "This Linux driver cannot launch a headless browser, and browser launches are unavailable until cancellation cleanup is supported. Only observation of an existing debuggable browser is available.",
            )
        } else {
            Refusal::new(
                "linux_browser_cleanup_unavailable",
                "This Linux driver cannot stop an in-flight browser mutation or launch reliably. Browser actions are unavailable until native cancellation cleanup is supported, even with foreground consent. Only browser observation, endpoint detection, and dialog inspection are available; nothing was changed.",
            )
        });
    }
    if prepare && windowed {
        return Some(Refusal::new(
            "linux_windowed_browser_unavailable",
            "The Linux browser runtime supports isolated headless browsers only. Visible browser launches are unavailable; keep windowed false.",
        ));
    }
    if prepare && !is_unset(args, "strategy") {
        return Some(Refusal::new(
            "linux_browser_profile_unavailable",
            "The Linux browser runtime cannot change or attach a personal browser profile for automation. Use an isolated_new or isolated_named headless profile; passive endpoint detection remains available.",
        ));
    }
    if name == "browser_dialog"
        && args.get("delivery_mode").and_then(Value::as_str) == Some("foreground")
        && !foreground
    {
        return Some(Refusal::new(
            "linux_background_unavailable",
            "A model-supplied foreground dialog mode cannot authorize visible computer use. Keep the headless background route.",
        ));
    }
    None
}

/// The driver ended the session a call named, and says that nothing was sent.
pub(super) fn is_session_death(reply: &Value) -> bool {
    let mentions_end = |text: &str| text.contains("has ended") && text.contains("start_session");
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        return reply.get("effect").and_then(Value::as_str) != Some("dispatched-unknown")
            && reply
                .get("error")
                .and_then(Value::as_str)
                .is_some_and(mentions_end);
    }
    let Some(result) = reply.get("result") else {
        return false;
    };
    if result.get("isError").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let structured = result.get("structuredContent");
    if matches!(
        structured
            .and_then(|value| value.get("code"))
            .and_then(Value::as_str),
        Some(
            "session_ended"
                | "session-expired"
                | "session_expired"
                | "unknown_session"
                | "session_not_found"
        )
    ) {
        return true;
    }
    let mut text = String::new();
    for part in result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        text.push_str(part.get("text").and_then(Value::as_str).unwrap_or_default());
        text.push('\n');
    }
    text.push_str(
        structured
            .and_then(|value| value.get("message"))
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    mentions_end(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(name: &str, args: Value, foreground: bool, control: bool) -> Option<&'static str> {
        linux_refusal(name, args.as_object().unwrap(), foreground, control).map(|r| r.code)
    }

    #[test]
    fn linux_uses_the_real_pointer_only_when_it_is_asked_for_by_name() {
        let desktop = json!({ "scope": "desktop", "x": 1, "y": 1 });
        assert_eq!(code("click", desktop.clone(), true, true), None);
        assert_eq!(
            code("click", desktop, false, true),
            Some("linux_background_unavailable")
        );
        assert_eq!(
            code("hotkey", json!({ "scope": "desktop" }), true, true),
            Some("linux_input_cleanup_unavailable")
        );
    }

    #[test]
    fn under_wayland_the_stop_button_is_enough_for_a_browser_without_a_window() {
        assert_eq!(browser_stop_problem(MonitorState::Ready), None);
        assert_eq!(
            browser_stop_problem(MonitorState::Unavailable(WAYLAND_SESSION)),
            None
        );
        for problem in ["linux_escape_shortcut_conflict", "input_monitor_idle"] {
            assert_eq!(
                browser_stop_problem(MonitorState::Unavailable(problem)),
                Some(problem)
            );
        }
    }

    #[test]
    fn linux_refuses_native_input_even_in_the_foreground() {
        for name in [
            "click",
            "drag",
            "scroll",
            "type_text",
            "press_key",
            "hotkey",
        ] {
            assert_eq!(
                code(name, json!({}), true, true),
                Some("linux_input_cleanup_unavailable")
            );
            assert_eq!(
                code(name, json!({}), false, true),
                Some("linux_background_unavailable")
            );
        }
        for name in ["bring_to_front", "invoke_menu", "set_window_frame"] {
            assert_eq!(
                code(name, json!({}), true, true),
                Some("linux_input_cleanup_unavailable")
            );
        }
        assert_eq!(
            code("click", json!({ "element_token": "t" }), true, true),
            Some("linux_semantic_target_unproven")
        );
        assert_eq!(
            code("select_text", json!({}), true, true),
            Some("unsupported_linux_operation")
        );
        assert_eq!(
            code("move_cursor", json!({ "scope": "desktop" }), true, true),
            Some("linux_input_cleanup_unavailable")
        );
    }

    #[test]
    fn linux_lets_an_app_act_on_its_own_control() {
        assert_eq!(code("click", json!({ "ref": "a1" }), false, false), None);
        assert_eq!(
            code("set_value", json!({ "ref": "a1" }), false, false),
            None
        );
        assert!(code("type_text", json!({ "ref": "a1" }), true, true).is_some());
        assert!(code("click", json!({ "x": 1, "y": 1 }), true, true).is_some());
    }

    #[test]
    fn linux_allows_reads_the_clipboard_and_the_overlay_cursor() {
        for name in [
            "get_window_state",
            "clipboard_read",
            "clipboard_write",
            "kill_app",
        ] {
            assert_eq!(code(name, json!({}), false, false), None);
        }
        assert_eq!(code("move_cursor", json!({}), false, false), None);
        assert_eq!(
            code("move_cursor", json!({ "scope": "window" }), false, false),
            None
        );
    }

    #[test]
    fn linux_opens_only_isolated_headless_browsers_of_a_driver_that_can_cancel() {
        let launch = json!({ "allow_launch": true, "profile": { "mode": "isolated_new" } });
        assert_eq!(code("browser_prepare", launch.clone(), false, true), None);
        assert_eq!(
            code("browser_prepare", launch, false, false),
            Some("linux_headless_browser_unavailable")
        );
        assert_eq!(
            code(
                "browser_prepare",
                json!({ "allow_launch": true, "windowed": true }),
                true,
                true
            ),
            Some("linux_windowed_browser_unavailable")
        );
        assert_eq!(
            code(
                "browser_prepare",
                json!({ "strategy": "attach" }),
                true,
                true
            ),
            Some("linux_browser_profile_unavailable")
        );
        assert_eq!(
            code("browser_click", json!({}), true, false),
            Some("linux_browser_cleanup_unavailable")
        );
        assert_eq!(code("browser_click", json!({}), false, true), None);
        assert_eq!(code("get_browser_state", json!({}), false, false), None);
        assert_eq!(
            code(
                "browser_dialog",
                json!({ "action": "inspect" }),
                false,
                false
            ),
            None
        );
        assert_eq!(
            code(
                "browser_dialog",
                json!({ "action": "accept", "delivery_mode": "foreground" }),
                false,
                true
            ),
            Some("linux_background_unavailable")
        );
    }

    #[test]
    fn a_session_the_driver_ended_is_told_apart_from_other_failures() {
        assert!(is_session_death(
            &json!({ "ok": false, "error": "session x has ended; call start_session" })
        ));
        assert!(!is_session_death(&json!({
            "ok": false,
            "effect": "dispatched-unknown",
            "error": "session x has ended; call start_session",
        })));
        assert!(is_session_death(&json!({
            "ok": true,
            "result": { "isError": true, "structuredContent": { "code": "session_expired" } },
        })));
        assert!(!is_session_death(&json!({ "ok": true, "result": {} })));
    }
}
