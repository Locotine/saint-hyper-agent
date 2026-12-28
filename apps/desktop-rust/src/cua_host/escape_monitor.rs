// FILE: cua_host/escape_monitor.rs
// Purpose: The Escape key as a global stop while an agent uses the computer.
// Layer: Desktop Computer-Use host.

/// What the host knows about the stop key right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MonitorState {
    Ready,
    Unavailable(&'static str),
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// A Wayland session, where no key grab covers every window.
pub(super) const WAYLAND_SESSION: &str = "linux_escape_portal_unverified";

#[cfg(target_os = "linux")]
pub(super) use linux::EscapeMonitor;

#[cfg(target_os = "linux")]
mod linux {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, GrabMode, ModMask};
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;

    use super::{MonitorState, WAYLAND_SESSION};

    const ESCAPE_KEYSYM: u32 = 0xff1b;

    /// Caps Lock and Num Lock must not hide the key, so it is grabbed with each of them.
    fn lock_states() -> [ModMask; 4] {
        [
            ModMask::from(0u16),
            ModMask::LOCK,
            ModMask::M2,
            ModMask::LOCK | ModMask::M2,
        ]
    }

    /// Why this session cannot have a stop key that covers every window, if it cannot.
    ///
    /// A key grab through XWayland does not see the keys of Wayland windows, so
    /// a Wayland session is never reported as ready.
    fn session_problem(lookup: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
        let value = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| !value.is_empty())
        };
        let session = value("XDG_SESSION_TYPE");
        if session.as_deref() == Some("wayland") || value("WAYLAND_DISPLAY").is_some() {
            return Some(WAYLAND_SESSION);
        }
        if value("DISPLAY").is_none() || session.as_deref() != Some("x11") {
            return Some("linux_escape_session_unavailable");
        }
        None
    }

    struct Grabber {
        connection: RustConnection,
        root: u32,
        keycodes: Vec<u8>,
        /// Cleared by the event thread when the connection to the display ends.
        alive: AtomicBool,
        armed: AtomicBool,
    }

    impl Grabber {
        fn connect() -> Result<Self, &'static str> {
            const FAILED: &str = "linux_escape_registration_failed";
            let (connection, screen) = x11rb::connect(None).map_err(|_| FAILED)?;
            let setup = connection.setup();
            let root = setup.roots.get(screen).ok_or(FAILED)?.root;
            let (first, last) = (setup.min_keycode, setup.max_keycode);
            let mapping = connection
                .get_keyboard_mapping(first, last - first + 1)
                .map_err(|_| FAILED)?
                .reply()
                .map_err(|_| FAILED)?;
            let width = usize::from(mapping.keysyms_per_keycode).max(1);
            let keycodes: Vec<u8> = mapping
                .keysyms
                .chunks(width)
                .zip(first..=last)
                .filter(|(symbols, _)| symbols.first() == Some(&ESCAPE_KEYSYM))
                .map(|(_, keycode)| keycode)
                .collect();
            if keycodes.is_empty() {
                return Err(FAILED);
            }
            Ok(Self {
                connection,
                root,
                keycodes,
                alive: AtomicBool::new(true),
                armed: AtomicBool::new(false),
            })
        }

        fn grab(&self) -> Result<(), &'static str> {
            for &keycode in &self.keycodes {
                for modifiers in lock_states() {
                    let taken = self
                        .connection
                        .grab_key(
                            false,
                            self.root,
                            modifiers,
                            keycode,
                            GrabMode::ASYNC,
                            GrabMode::ASYNC,
                        )
                        .map_err(|_| "linux_escape_registration_failed")?
                        .check();
                    if taken.is_err() {
                        self.release();
                        return Err("linux_escape_shortcut_conflict");
                    }
                }
            }
            self.armed.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn release(&self) {
            self.armed.store(false, Ordering::SeqCst);
            for &keycode in &self.keycodes {
                for modifiers in lock_states() {
                    let _ = self.connection.ungrab_key(keycode, self.root, modifiers);
                }
            }
            let _ = self.connection.flush();
        }
    }

    /// Takes the Escape key only while an agent is using the computer.
    #[derive(Default)]
    pub(in crate::cua_host) struct EscapeMonitor {
        grabber: Mutex<Option<Arc<Grabber>>>,
    }

    impl EscapeMonitor {
        /// Takes the key if it is not held yet, and says whether it works.
        pub fn arm(&self, on_escape: Arc<dyn Fn() + Send + Sync>) -> MonitorState {
            if let Some(problem) = session_problem(|name| std::env::var(name).ok()) {
                return MonitorState::Unavailable(problem);
            }
            let Ok(mut slot) = self.grabber.lock() else {
                return MonitorState::Unavailable("linux_escape_registration_failed");
            };
            if let Some(grabber) = slot.as_ref() {
                if grabber.alive.load(Ordering::SeqCst) {
                    if grabber.armed.load(Ordering::SeqCst) {
                        return MonitorState::Ready;
                    }
                    return match grabber.grab() {
                        Ok(()) => MonitorState::Ready,
                        Err(problem) => MonitorState::Unavailable(problem),
                    };
                }
                *slot = None;
            }
            let grabber = match Grabber::connect() {
                Ok(grabber) => Arc::new(grabber),
                Err(problem) => return MonitorState::Unavailable(problem),
            };
            let listener = Arc::clone(&grabber);
            let listening = std::thread::Builder::new()
                .name("saint-computer-escape".to_string())
                .spawn(move || {
                    while let Ok(event) = listener.connection.wait_for_event() {
                        if matches!(event, Event::KeyPress(_))
                            && listener.armed.load(Ordering::SeqCst)
                        {
                            on_escape();
                        }
                    }
                    listener.alive.store(false, Ordering::SeqCst);
                    if listener.armed.swap(false, Ordering::SeqCst) {
                        // The key can no longer stop the agent, so stop it now.
                        on_escape();
                    }
                });
            if listening.is_err() {
                return MonitorState::Unavailable("linux_escape_registration_failed");
            }
            let state = match grabber.grab() {
                Ok(()) => MonitorState::Ready,
                Err(problem) => MonitorState::Unavailable(problem),
            };
            *slot = Some(grabber);
            state
        }

        /// Gives the key back to the other applications.
        pub fn disarm(&self) {
            if let Ok(slot) = self.grabber.lock() {
                if let Some(grabber) = slot.as_ref() {
                    if grabber.armed.load(Ordering::SeqCst) {
                        grabber.release();
                    }
                }
            }
        }

        pub fn state(&self) -> MonitorState {
            if let Some(problem) = session_problem(|name| std::env::var(name).ok()) {
                return MonitorState::Unavailable(problem);
            }
            let armed = self.grabber.lock().ok().is_some_and(|slot| {
                slot.as_ref().is_some_and(|grabber| {
                    grabber.alive.load(Ordering::SeqCst) && grabber.armed.load(Ordering::SeqCst)
                })
            });
            if armed {
                MonitorState::Ready
            } else {
                MonitorState::Unavailable("input_monitor_idle")
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::session_problem;

        #[test]
        fn only_a_plain_x11_session_can_have_a_global_stop_key() {
            let session = |vars: &'static [(&'static str, &'static str)]| {
                session_problem(move |name| {
                    vars.iter()
                        .find(|(key, _)| *key == name)
                        .map(|(_, value)| (*value).to_string())
                })
            };
            assert_eq!(
                session(&[("DISPLAY", ":0"), ("XDG_SESSION_TYPE", "x11")]),
                None
            );
            assert_eq!(
                session(&[
                    ("DISPLAY", ":0"),
                    ("XDG_SESSION_TYPE", "x11"),
                    ("WAYLAND_DISPLAY", "wayland-0"),
                ]),
                Some("linux_escape_portal_unverified")
            );
            assert_eq!(
                session(&[("DISPLAY", ":0")]),
                Some("linux_escape_session_unavailable")
            );
            assert_eq!(
                session(&[("XDG_SESSION_TYPE", "x11")]),
                Some("linux_escape_session_unavailable")
            );
        }
    }
}

/// Escape on Windows: a keyboard hook that only listens, so the key still reaches the app.
#[cfg(target_os = "windows")]
pub(super) use hook::EscapeMonitor;

#[cfg(target_os = "windows")]
mod hook {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;

    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx,
        HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, WH_KEYBOARD_LL, WM_KEYDOWN, WM_QUIT,
    };

    use super::MonitorState;

    const FAILED: &str = "windows_escape_hook_unavailable";
    const START_WAIT: Duration = Duration::from_secs(2);

    thread_local! {
        /// Windows calls the hook on the thread that set it.
        static PRESSED: RefCell<Option<mpsc::Sender<()>>> = const { RefCell::new(None) };
    }

    unsafe extern "system" fn on_key(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 && message.0 == WM_KEYDOWN as usize {
            // SAFETY: for HC_ACTION Windows passes a KBDLLHOOKSTRUCT that lives for this call.
            let key = unsafe { &*(data.0 as *const KBDLLHOOKSTRUCT) };
            // A key an agent sends must not stop it, and Ctrl+Shift+Escape opens the task manager.
            let chord = [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
                .iter()
                .any(|held| unsafe { GetAsyncKeyState(i32::from(held.0)) } < 0);
            if key.vkCode == u32::from(VK_ESCAPE.0) && key.flags.0 & LLKHF_INJECTED.0 == 0 && !chord
            {
                // Windows drops a hook that takes long, so the work happens elsewhere.
                PRESSED.with_borrow(|pressed| {
                    if let Some(pressed) = pressed {
                        let _ = pressed.send(());
                    }
                });
            }
        }
        unsafe { CallNextHookEx(None, code, message, data) }
    }

    struct Hook {
        thread: u32,
        alive: Arc<AtomicBool>,
    }

    #[derive(Default)]
    pub(in crate::cua_host) struct EscapeMonitor {
        hook: Mutex<Option<Hook>>,
    }

    impl EscapeMonitor {
        pub fn arm(&self, on_escape: Arc<dyn Fn() + Send + Sync>) -> MonitorState {
            let Ok(mut slot) = self.hook.lock() else {
                return MonitorState::Unavailable(FAILED);
            };
            if slot
                .as_ref()
                .is_some_and(|hook| hook.alive.load(Ordering::SeqCst))
            {
                return MonitorState::Ready;
            }
            *slot = None;
            let (pressed, presses) = mpsc::channel();
            let (started, starting) = mpsc::channel();
            let alive = Arc::new(AtomicBool::new(true));
            let running = Arc::clone(&alive);
            let hooking = std::thread::Builder::new()
                .name("saint-computer-escape".to_string())
                .spawn(move || {
                    PRESSED.set(Some(pressed));
                    let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(on_key), None, 0) };
                    let _ = started.send(hook.is_ok().then(|| unsafe { GetCurrentThreadId() }));
                    if let Ok(hook) = hook {
                        let mut message = MSG::default();
                        // Ends with WM_QUIT or an error; the hook needs this loop to be called.
                        while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {}
                        let _ = unsafe { UnhookWindowsHookEx(hook) };
                    }
                    running.store(false, Ordering::SeqCst);
                    PRESSED.set(None);
                });
            let listening = std::thread::Builder::new()
                .name("saint-computer-escape-stop".to_string())
                .spawn(move || {
                    while presses.recv().is_ok() {
                        on_escape();
                    }
                });
            let thread = starting.recv_timeout(START_WAIT).ok().flatten();
            let (Ok(_), Ok(_), Some(thread)) = (hooking, listening, thread) else {
                return MonitorState::Unavailable(FAILED);
            };
            *slot = Some(Hook { thread, alive });
            MonitorState::Ready
        }

        pub fn disarm(&self) {
            if let Some(hook) = self.hook.lock().ok().and_then(|mut slot| slot.take()) {
                let _ = unsafe { PostThreadMessageW(hook.thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
            }
        }

        pub fn state(&self) -> MonitorState {
            let slot = self.hook.lock();
            let alive = slot.is_ok_and(|slot| {
                slot.as_ref()
                    .is_some_and(|hook| hook.alive.load(Ordering::SeqCst))
            });
            if alive {
                MonitorState::Ready
            } else {
                MonitorState::Unavailable(FAILED)
            }
        }
    }
}

/// Escape on macOS: the bundled helper owns the event tap and reports the key by lines of JSON.
#[cfg(target_os = "macos")]
pub(super) use helper::EscapeMonitor;

#[cfg(any(target_os = "macos", all(test, unix)))]
mod helper {
    use std::io::{BufRead, BufReader, Write};
    use std::path::PathBuf;
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    use std::time::Duration;

    use serde_json::Value;

    use super::MonitorState;

    const MISSING: &str = "macos_escape_helper_missing";
    const NO_PERMISSION: &str = "input_monitoring_required";
    const FAILED: &str = "macos_escape_tap_unavailable";
    const IDLE: &str = "input_monitor_idle";
    const START_WAIT: Duration = Duration::from_secs(2);

    struct Shared {
        /// `None` while the helper has not said anything yet.
        state: Mutex<Option<MonitorState>>,
        changed: Condvar,
    }

    impl Shared {
        fn set(&self, state: MonitorState) -> Option<MonitorState> {
            let mut slot = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let before = slot.replace(state);
            self.changed.notify_all();
            before
        }

        fn get(&self) -> Option<MonitorState> {
            *self.state.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    struct Helper {
        child: Child,
        /// Closing it ends the helper's listening, whatever happens to Saint.
        _commands: ChildStdin,
        shared: Arc<Shared>,
    }

    impl Drop for Helper {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    pub(in crate::cua_host) struct EscapeMonitor {
        program: Option<PathBuf>,
        helper: Mutex<Option<Helper>>,
    }

    impl Default for EscapeMonitor {
        fn default() -> Self {
            Self::with(crate::appsnap::AppSnapHost::resolve_helper_binary_path())
        }
    }

    impl EscapeMonitor {
        pub fn with(program: PathBuf) -> Self {
            Self {
                program: Some(program).filter(|program| program.is_file()),
                helper: Mutex::new(None),
            }
        }

        fn start(&self, on_escape: Arc<dyn Fn() + Send + Sync>) -> Result<Helper, &'static str> {
            let program = self.program.as_ref().ok_or(MISSING)?;
            let mut child = Command::new(program)
                .arg("--escape-monitor")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|_| FAILED)?;
            let shared = Arc::new(Shared {
                state: Mutex::new(None),
                changed: Condvar::new(),
            });
            let (Some(mut commands), Some(lines)) = (child.stdin.take(), child.stdout.take())
            else {
                return Err(FAILED);
            };
            let heard = Arc::clone(&shared);
            let listening = std::thread::Builder::new()
                .name("saint-computer-escape".to_string())
                .spawn(move || {
                    for line in BufReader::new(lines).lines().map_while(Result::ok) {
                        let said: Value = serde_json::from_str(&line).unwrap_or_default();
                        let state = match (said["type"].as_str(), said["code"].as_str()) {
                            (Some("escape"), _) => {
                                on_escape();
                                continue;
                            }
                            (Some("ready"), _) => MonitorState::Ready,
                            (Some("error"), Some("input-monitoring-required")) => {
                                MonitorState::Unavailable(NO_PERMISSION)
                            }
                            (Some("error"), _) => MonitorState::Unavailable(FAILED),
                            _ => continue,
                        };
                        let before = heard.set(state);
                        if before == Some(MonitorState::Ready) && state != MonitorState::Ready {
                            // The key can no longer stop the agent, so stop it now.
                            on_escape();
                        }
                    }
                    if heard.set(MonitorState::Unavailable(FAILED)) == Some(MonitorState::Ready) {
                        on_escape();
                    }
                });
            let armed = commands.write_all(b"arm\n").and_then(|()| commands.flush());
            let helper = Helper {
                child,
                _commands: commands,
                shared,
            };
            if listening.is_err() || armed.is_err() {
                return Err(FAILED);
            }
            Ok(helper)
        }

        /// Starts to listen, and says whether it works. The helper asks macOS again by itself
        /// once the person has given the permission.
        pub fn arm(&self, on_escape: Arc<dyn Fn() + Send + Sync>) -> MonitorState {
            let mut slot = self.helper.lock().unwrap_or_else(PoisonError::into_inner);
            let running = slot
                .as_mut()
                .is_some_and(|helper| matches!(helper.child.try_wait(), Ok(None)));
            if !running {
                *slot = None;
                match self.start(on_escape) {
                    Ok(helper) => *slot = Some(helper),
                    Err(problem) => return MonitorState::Unavailable(problem),
                }
            }
            let Some(helper) = slot.as_ref() else {
                return MonitorState::Unavailable(FAILED);
            };
            let shared = Arc::clone(&helper.shared);
            drop(slot);
            let state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            let waited = shared
                .changed
                .wait_timeout_while(state, START_WAIT, |s| s.is_none());
            let state = *waited.unwrap_or_else(PoisonError::into_inner).0;
            state.unwrap_or(MonitorState::Unavailable(FAILED))
        }

        pub fn disarm(&self) {
            // Said first, so that the end of the helper is not taken for a failure.
            let mut slot = self.helper.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(helper) = slot.take() {
                helper.shared.set(MonitorState::Unavailable(IDLE));
            }
        }

        pub fn state(&self) -> MonitorState {
            let slot = self.helper.lock().unwrap_or_else(PoisonError::into_inner);
            let state = slot.as_ref().map(|helper| helper.shared.get());
            state
                .unwrap_or(Some(MonitorState::Unavailable(IDLE)))
                .unwrap_or(MonitorState::Unavailable(FAILED))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// A stand-in for the macOS helper that speaks its protocol.
        fn monitor(script: &str) -> (EscapeMonitor, PathBuf) {
            use std::os::unix::fs::PermissionsExt;
            let path = std::env::temp_dir().join(format!("saint-esc-{}", uuid::Uuid::new_v4()));
            std::fs::write(&path, format!("#!/bin/sh\nread command\n{script}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            (EscapeMonitor::with(path.clone()), path)
        }

        fn counted() -> (Arc<dyn Fn() + Send + Sync>, Arc<AtomicUsize>) {
            let count = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&count);
            let count_one = move || {
                counter.fetch_add(1, Ordering::SeqCst);
            };
            (Arc::new(count_one), count)
        }

        fn wait_for(count: &AtomicUsize, wanted: usize) {
            for _ in 0..200 {
                if count.load(Ordering::SeqCst) == wanted {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("{} stops instead of {wanted}", count.load(Ordering::SeqCst));
        }

        #[test]
        fn the_helper_reports_escape_and_its_own_end_stops_the_agent() {
            let (monitor, path) = monitor(
                r#"echo '{"type":"ready"}'; echo '{"type":"physical-input"}'; echo '{"type":"escape"}'; sleep 0.3"#,
            );
            let (stop, stops) = counted();
            assert_eq!(monitor.state(), MonitorState::Unavailable(IDLE));
            assert_eq!(monitor.arm(stop), MonitorState::Ready);
            wait_for(&stops, 1);
            wait_for(&stops, 2);
            assert_eq!(monitor.state(), MonitorState::Unavailable(FAILED));
            std::fs::remove_file(path).unwrap();
        }

        #[test]
        fn a_missing_permission_is_named_and_a_disarmed_key_stops_nothing() {
            let (denied, path) =
                monitor(r#"echo '{"type":"error","code":"input-monitoring-required"}'; sleep 5"#);
            let (stop, stops) = counted();
            assert_eq!(denied.arm(stop), MonitorState::Unavailable(NO_PERMISSION));
            std::fs::remove_file(path).unwrap();

            let (ready, path) = monitor(r#"echo '{"type":"ready"}'; exec sleep 5"#);
            let (stop, quiet) = counted();
            assert_eq!(ready.arm(stop), MonitorState::Ready);
            ready.disarm();
            assert_eq!(ready.state(), MonitorState::Unavailable(IDLE));
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(
                quiet.load(Ordering::SeqCst) + stops.load(Ordering::SeqCst),
                0
            );
            std::fs::remove_file(path).unwrap();
            let (stop, _) = counted();
            let missing = EscapeMonitor::with("/nonexistent".into());
            assert_eq!(missing.arm(stop), MonitorState::Unavailable(MISSING));
        }
    }
}
