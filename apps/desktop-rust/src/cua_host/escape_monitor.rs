// FILE: cua_host/escape_monitor.rs
// Purpose: The Escape key as a global stop while an agent uses the computer (Linux, X11).
// Layer: Desktop Computer-Use host.

/// What the host knows about the stop key right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MonitorState {
    Ready,
    Unavailable(&'static str),
}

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

    use super::MonitorState;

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
            return Some("linux_escape_portal_unverified");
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
