// FILE: cua_host.rs
// Purpose: Manages the bundled `cua-driver` Rust binary, `SAINT_CUA_HOST_SOCKET` local RPC
//          server, bidirectional driver proxy, safety/shield state, and native computer
//          frame tap (`computerPreview.frame`).
// Layer: Desktop Computer-Use host.

use std::collections::{BTreeSet, HashMap};
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use uuid::Uuid;

use crate::state::{SaintPaths, APP_BUNDLE_ID};
use crate::window_state::{
    read_agent_cursor_preference, write_agent_cursor_preference, AgentCursorStylePreference,
};

mod admission;
mod calls;
#[cfg(target_os = "linux")]
mod desktop_pauses;
mod escape_monitor;
#[cfg(target_os = "linux")]
mod linux_access;
#[cfg(target_os = "linux")]
mod linux_apps;
#[cfg(target_os = "linux")]
mod linux_input;

#[cfg(target_os = "windows")]
mod windows_input;

use calls::{DriverSessions, Recent, Task};

pub const CUA_CURSOR_IDLE_HIDE_MS: u64 = 60_000;
pub const MAX_CUA_SOCKET_LINE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_CUA_DRIVER_RESPONSE_BYTES: usize = 96 * 1024 * 1024;
pub const COMPUTER_PREVIEW_BINARY_HEADER_BYTES: usize = 16;

/// Packs a computer-preview JPEG frame as `[u64 LE window_id][u64 LE seq][jpeg bytes]`
/// for zero-JSON binary streaming over a Tauri v2 `Channel<InvokeResponseBody>`.
pub fn pack_computer_preview_frame_binary(window_id: u64, seq: u64, jpeg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(COMPUTER_PREVIEW_BINARY_HEADER_BYTES + jpeg.len());
    out.extend_from_slice(&window_id.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(jpeg);
    out
}
/// How long quitting may wait for the driver to close its browsers.
const QUIT_LIMIT: Duration = Duration::from_secs(3);
#[cfg(target_os = "linux")]
const WAYLAND_BACKEND_ENV: &str = "CUA_DRIVER_RS_ENABLE_WAYLAND";

/// Without its Wayland backend the driver asks XWayland alone, which lists no Wayland window and
/// refuses to capture the screen. A choice the user made in the environment stays.
#[cfg(target_os = "linux")]
fn wants_wayland_backend(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    env("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty())
        && env(WAYLAND_BACKEND_ENV).is_none()
}

const DRIVER_CONNECT_MAX_WAIT: Duration = Duration::from_secs(5);
const DRIVER_CONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(50);
const DRIVER_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DRIVER_CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
const PREVIEW_TAP_POLL_INTERVAL: Duration = Duration::from_millis(500);
const DRIVER_MISSING: &str = "Cua Driver is not bundled. Run the provisioning script (`node apps/desktop-rust/scripts/provision-cua-driver.mjs`), then relaunch Saint.";
const SETUP_UNAVAILABLE: &str = "Start Saint inside your desktop session with its display and accessibility bus available. Screen capture and input depend on the desktop, and there is no permission guide on this system.";
const DRIVER_VERSION: &str = "0.28.2";
const DRIVER_NATIVE_REVISION: u64 = 40;

#[cfg(unix)]
type DriverStream = tokio::net::UnixStream;
#[cfg(target_os = "windows")]
type DriverStream = tokio::net::windows::named_pipe::NamedPipeClient;

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn host_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        "linux"
    }
}

fn input_is_released(reply: &Value, pid: u32, admission: &str) -> bool {
    let result = reply.get("result").unwrap_or(&Value::Null);
    reply.get("ok").and_then(Value::as_bool) == Some(true)
        && result.get("pid").and_then(Value::as_u64) == Some(u64::from(pid))
        && result.get("cleanup_complete").and_then(Value::as_bool) == Some(true)
        && result.get("pending_input").and_then(Value::as_u64) == Some(0)
        && result.get(admission).and_then(Value::as_bool) == Some(true)
}

/// Windows ships the driver as its makers publish it, which names no revision of Saint's.
fn is_built_in_revision(revision: Option<u64>, as_published: bool) -> bool {
    revision == (!as_published).then_some(DRIVER_NATIVE_REVISION)
}

fn is_valid_shield_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[derive(Clone, Debug)]
struct PreviewTarget {
    window_id: u64,
    thread_id: Option<String>,
}

#[derive(Default)]
struct DriverMetadataState {
    handshaken: bool,
    native_revision: Option<u64>,
    browser_input_control: bool,
    driver_pid: Option<u32>,
    input_epoch: u64,
}

#[derive(Default)]
struct HostControlState {
    desktop_epoch: u64,
    desktop_interruptions: u64,
    desktop_pauses: BTreeSet<String>,
    admission_closed: bool,
    admission_closed_reason: Option<String>,
    active_tasks: HashMap<String, Task>,
    stopped_tasks: Recent<Task>,
    /// The task whose input the driver is carrying out right now.
    input_task: Option<Task>,
    /// Set by a stop key press or a lock: look again before acting.
    desktop_observation_required: bool,
    browser_observation_required: bool,
    /// The pages an agent has looked at, with the epoch in which it did.
    seen_pages: HashMap<String, u64>,
    input_blocked_until: Option<std::time::Instant>,
    /// The driver could not confirm that it released the input of an action.
    input_cleanup_pending: bool,
    /// Counts the drivers that were started.
    generation: u64,
    preview_target: Option<PreviewTarget>,
    /// The size of the last picture of the whole screen an agent got, and the epoch it is from.
    screen_picture: Option<((f64, f64), u64)>,
    metadata: DriverMetadataState,
    /// An action was sent to the driver and its answer was not read.
    unanswered_input: bool,
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub struct ComputerPreviewFrameEvent {
    pub window_id: u64,
    pub seq: u64,
    pub jpeg: Vec<u8>,
}

enum DriverRpcError {
    NotDispatched(String),
    DispatchedUnknown(String),
}

pub struct CuaDriverHost {
    paths: SaintPaths,
    socket_path: String,
    driver_socket_path: String,
    external_driver_socket: bool,
    preview_subscribed: AtomicBool,
    preview_loop_running: AtomicBool,
    preview_seq: AtomicU64,
    socket_started: AtomicBool,
    driver_child: Mutex<Option<Child>>,
    control: Mutex<HostControlState>,
    /// Follows `desktop_epoch`: a change cancels the calls of the epoch before it.
    epoch: tokio::sync::watch::Sender<u64>,
    sessions: tokio::sync::Mutex<DriverSessions>,
    /// Two stops at once must not both ask the driver.
    interrupting: tokio::sync::Mutex<()>,
    escape: escape_monitor::EscapeMonitor,
    #[cfg(target_os = "linux")]
    access: linux_access::Accessibility,
    #[cfg(target_os = "linux")]
    real_input: linux_input::RealInput,
    app_handle: Mutex<Option<tauri::AppHandle>>,
    preview_channel: Mutex<Option<tauri::ipc::Channel<tauri::ipc::InvokeResponseBody>>>,
    #[cfg(test)]
    test_preview_sink: Mutex<Option<Arc<Mutex<Vec<ComputerPreviewFrameEvent>>>>>,
    /// Stands for a working stop key, which a test machine need not have.
    #[cfg(test)]
    test_stop_key: AtomicBool,
}

/// Deletes the sockets like `own` whose Saint is gone: one that was killed or crashed leaves its
/// own behind, and every start makes new ones.
#[cfg(unix)]
fn sweep_dead_sockets(own: &Path) {
    let (Some(folder), Some(name)) = (own.parent(), own.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let kind = &name[..name.rfind('-').map_or(0, |at| at + 1)];
    let is_ours = |name: &str| {
        let id = name
            .strip_prefix(kind)
            .and_then(|rest| rest.strip_suffix(".sock"));
        !kind.is_empty()
            && id.is_some_and(|id| id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        if !entry.file_name().to_str().is_some_and(is_ours) {
            continue;
        }
        // One that was made just now may not listen yet.
        let age = entry.metadata().and_then(|file| file.modified()).ok();
        let is_old = age
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age.as_secs() > 60);
        let refused = |path: &Path| {
            let answer = std::os::unix::net::UnixStream::connect(path);
            answer.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused)
        };
        if is_old && refused(&entry.path()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

impl CuaDriverHost {
    pub fn new(paths: SaintPaths) -> Self {
        let id = &Uuid::new_v4().simple().to_string()[..12];
        let (socket_path, driver_socket_path) = if cfg!(target_os = "windows") {
            (
                format!(r"\\.\pipe\saint-cua-host-{id}"),
                format!(r"\\.\pipe\saint-cua-driver-{id}"),
            )
        } else {
            const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;
            let host_in_state = paths
                .state_dir
                .join(format!("saint-cua-host-{id}.sock"))
                .to_string_lossy()
                .into_owned();
            let driver_in_state = paths
                .state_dir
                .join(format!("saint-cua-driver-{id}.sock"))
                .to_string_lossy()
                .into_owned();
            if host_in_state.len() <= MAX_UNIX_SOCKET_PATH_BYTES
                && driver_in_state.len() <= MAX_UNIX_SOCKET_PATH_BYTES
            {
                (host_in_state, driver_in_state)
            } else {
                #[cfg(unix)]
                let short_dir = {
                    use std::os::unix::fs::PermissionsExt;
                    let uid = unsafe { libc::geteuid() };
                    let dir = PathBuf::from("/tmp").join(format!("sc-{uid}"));
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
                    dir
                };
                #[cfg(not(unix))]
                let short_dir = std::env::temp_dir();
                (
                    short_dir
                        .join(format!("h-{id}.sock"))
                        .to_string_lossy()
                        .into_owned(),
                    short_dir
                        .join(format!("d-{id}.sock"))
                        .to_string_lossy()
                        .into_owned(),
                )
            }
        };

        #[cfg(unix)]
        for socket in [&socket_path, &driver_socket_path] {
            sweep_dead_sockets(Path::new(socket));
        }

        Self {
            paths,
            socket_path,
            driver_socket_path,
            external_driver_socket: false,
            preview_subscribed: AtomicBool::new(false),
            preview_loop_running: AtomicBool::new(false),
            preview_seq: AtomicU64::new(0),
            socket_started: AtomicBool::new(false),
            driver_child: Mutex::new(None),
            control: Mutex::new(HostControlState::default()),
            epoch: tokio::sync::watch::Sender::new(0),
            sessions: tokio::sync::Mutex::new(DriverSessions::default()),
            interrupting: tokio::sync::Mutex::new(()),
            escape: escape_monitor::EscapeMonitor::default(),
            #[cfg(target_os = "linux")]
            access: linux_access::Accessibility::default(),
            #[cfg(target_os = "linux")]
            real_input: linux_input::RealInput::default(),
            app_handle: Mutex::new(None),
            preview_channel: Mutex::new(None),
            #[cfg(test)]
            test_preview_sink: Mutex::new(None),
            #[cfg(test)]
            test_stop_key: AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    fn with_external_driver_socket(
        paths: SaintPaths,
        driver_socket_path: String,
        driver_pid: Option<u32>,
    ) -> Self {
        let mut host = Self::new(paths);
        host.driver_socket_path = driver_socket_path;
        host.external_driver_socket = true;
        if let Ok(mut ctrl) = host.control.lock() {
            ctrl.metadata.driver_pid = driver_pid;
        }
        host
    }

    #[cfg(test)]
    fn attach_test_preview_sink(&self, sink: Arc<Mutex<Vec<ComputerPreviewFrameEvent>>>) {
        if let Ok(mut guard) = self.test_preview_sink.lock() {
            *guard = Some(sink);
        }
    }

    pub fn socket_path(&self) -> &str {
        &self.socket_path
    }

    pub fn attach_app_handle(&self, handle: tauri::AppHandle) {
        if let Ok(mut guard) = self.app_handle.lock() {
            *guard = Some(handle);
        }
    }

    pub fn resolve_driver_binary_path() -> PathBuf {
        let bin_name = if cfg!(target_os = "windows") {
            "cua-driver.exe"
        } else {
            "cua-driver"
        };
        // Tauri's resource dir: next to the exe on Windows, `Contents/Resources`
        // on macOS, `/usr/lib/<product>` (also inside an AppImage) on Linux.
        if let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(PathBuf::from))
        {
            let candidates = [
                dir.clone(),
                dir.join("../Resources"),
                dir.join("../lib/Saint Hyper Agent"),
                dir.join("../lib/Saint"),
                dir.join("../lib/saint"),
            ];
            for base in candidates {
                let candidate = base.join("resources").join("cua-driver").join(bin_name);
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("desktop-rust/resources/cua-driver")
            .join(bin_name)
    }

    pub fn subscribe_preview(
        self: &Arc<Self>,
        channel: Option<tauri::ipc::Channel<tauri::ipc::InvokeResponseBody>>,
    ) {
        if let Ok(mut guard) = self.preview_channel.lock() {
            *guard = channel;
        }
        self.preview_subscribed.store(true, Ordering::SeqCst);
        self.ensure_preview_poll_loop();
    }

    pub fn unsubscribe_preview(&self) {
        self.preview_subscribed.store(false, Ordering::SeqCst);
        if let Ok(mut guard) = self.preview_channel.lock() {
            *guard = None;
        }
    }

    /// Pauses Computer whenever the desktop is locked or asleep.
    pub fn watch_desktop(self: &Arc<Self>) {
        #[cfg(target_os = "linux")]
        desktop_pauses::watch(Arc::clone(self));
    }

    pub fn set_cursor_style(
        &self,
        style: Option<AgentCursorStylePreference>,
    ) -> Result<(), String> {
        write_agent_cursor_preference(&self.paths.agent_cursor_preference_path, style)
            .map_err(|e| e.to_string())
    }

    fn emit_preview_frame(&self, window_id: u64, jpeg: Vec<u8>) {
        if jpeg.is_empty() || !self.preview_subscribed.load(Ordering::SeqCst) {
            return;
        }
        let seq = self.preview_seq.fetch_add(1, Ordering::SeqCst) + 1;
        #[cfg(test)]
        if let Some(sink) = self.test_preview_sink.lock().ok().and_then(|g| g.clone()) {
            if let Ok(mut frames) = sink.lock() {
                frames.push(ComputerPreviewFrameEvent {
                    window_id,
                    seq,
                    jpeg: jpeg.clone(),
                });
            }
        }
        let channel = self
            .preview_channel
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        if let Some(channel) = channel {
            let frame_bytes = pack_computer_preview_frame_binary(window_id, seq, &jpeg);
            let _ = channel.send(tauri::ipc::InvokeResponseBody::Raw(frame_bytes));
            return;
        }
        let app = self.app_handle.lock().ok().and_then(|g| g.clone());
        if let Some(app_handle) = app {
            #[derive(serde::Serialize)]
            #[serde(rename_all = "camelCase")]
            struct FallbackPreviewFrame<'a> {
                window_id: u64,
                seq: u64,
                jpeg_base64: &'a str,
            }
            let jpeg_base64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
            crate::emit_app_event(
                &app_handle,
                "computerPreview.frame",
                &FallbackPreviewFrame {
                    window_id,
                    seq,
                    jpeg_base64: &jpeg_base64,
                },
            );
        }
    }

    fn ensure_preview_poll_loop(self: &Arc<Self>) {
        if self.preview_loop_running.swap(true, Ordering::SeqCst) {
            return;
        }
        let host = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            loop {
                if !host.preview_subscribed.load(Ordering::SeqCst) {
                    break;
                }
                let target = host.control.lock().ok().and_then(|ctrl| {
                    if ctrl.active_tasks.is_empty() || ctrl.admission_closed {
                        None
                    } else {
                        ctrl.preview_target.clone()
                    }
                });
                if let Some(target) = target {
                    if host.is_driver_alive() {
                        let req = json!({
                            "method": "call",
                            "name": "get_window_state",
                            "args": {
                                "window_id": target.window_id,
                                "include_screenshot": true,
                                "format": "jpeg",
                            }
                        });
                        if let Ok(resp) = host
                            .send_driver_request(&req, false, Duration::from_secs(3))
                            .await
                        {
                            if resp.get("ok").and_then(Value::as_bool) == Some(true) {
                                if let Some(result) = resp.get("result") {
                                    if let Some(jpeg) = extract_jpeg_from_driver_result(result) {
                                        host.emit_preview_frame(target.window_id, jpeg);
                                    }
                                }
                            }
                        }
                    }
                }
                tokio::time::sleep(PREVIEW_TAP_POLL_INTERVAL).await;
            }
            host.preview_loop_running.store(false, Ordering::SeqCst);
        });
    }

    fn is_driver_alive(&self) -> bool {
        if self.external_driver_socket {
            return true;
        }
        let Ok(mut guard) = self.driver_child.lock() else {
            return false;
        };
        if let Some(ref mut child) = *guard {
            return matches!(child.try_wait(), Ok(None));
        }
        false
    }

    fn current_driver_pid(&self) -> Option<u32> {
        if let Ok(guard) = self.driver_child.lock() {
            if let Some(ref child) = *guard {
                if let Some(pid) = child.id() {
                    return Some(pid);
                }
            }
        }
        self.control
            .lock()
            .ok()
            .and_then(|ctrl| ctrl.metadata.driver_pid)
    }

    pub fn ensure_driver_started(&self) -> Result<String, String> {
        if self.external_driver_socket {
            return Ok(self.driver_socket_path.clone());
        }
        let binary = Self::resolve_driver_binary_path();
        if !binary.is_file() {
            return Err(DRIVER_MISSING.to_string());
        }
        let mut guard = self
            .driver_child
            .lock()
            .map_err(|_| "Cua driver lock poisoned".to_string())?;
        if let Some(ref mut child) = *guard {
            if matches!(child.try_wait(), Ok(None)) {
                return Ok(self.driver_socket_path.clone());
            }
        }
        let driver_state_dir = self.paths.state_dir.join("cua-driver-state");
        let _ = std::fs::create_dir_all(&driver_state_dir);

        #[cfg(not(target_os = "windows"))]
        {
            let _ = std::fs::remove_file(&self.driver_socket_path);
        }

        let mut cmd = Command::new(&binary);
        cmd.args([
            "serve",
            "--embedded",
            "--socket",
            &self.driver_socket_path,
            // The driver of Windows has no such cursor and ignores this.
            "--compact-cursor",
            "--idle-hide-ms",
            &CUA_CURSOR_IDLE_HIDE_MS.to_string(),
        ])
        .env("CUA_DRIVER_EMBEDDED", "1")
        .env("CUA_DRIVER_HOST_BUNDLE_ID", APP_BUNDLE_ID)
        .env("CUA_DRIVER_PERMISSION_MODE", "standard")
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
        .env("CUA_DRIVER_RS_UPDATE_CHECK", "0")
        .env("SAINT_CUA_FOREGROUND_OBSERVATION_MS", "100")
        .env("SAINT_CUA_BACKGROUND_OBSERVATION_MS", "350")
        .env("CUA_DRIVER_PARENT_LIVENESS_STDIN", "1")
        .env(
            "CUA_DRIVER_EMBEDDED_HOST_PID",
            std::process::id().to_string(),
        )
        .env("CUA_DRIVER_RS_HOME", &driver_state_dir)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

        #[cfg(target_os = "windows")]
        {
            cmd.creation_flags(0x0800_0000);
        }

        crate::clear_injected_linux_webkit_env(cmd.as_std_mut());
        #[cfg(target_os = "linux")]
        if wants_wayland_backend(|name| std::env::var_os(name)) {
            cmd.env(WAYLAND_BACKEND_ENV, "1");
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn cua-driver: {e}"))?;
        let spawned_pid = child.id();
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                while let Ok(Some(_)) = reader.next_line().await {}
            });
        }
        *guard = Some(child);
        if let Ok(mut ctrl) = self.control.lock() {
            ctrl.generation = ctrl.generation.wrapping_add(1);
            ctrl.input_cleanup_pending = false;
            ctrl.unanswered_input = false;
            ctrl.seen_pages.clear();
            ctrl.metadata = DriverMetadataState {
                handshaken: false,
                native_revision: None,
                browser_input_control: false,
                driver_pid: spawned_pid,
                input_epoch: 0,
            };
        }
        Ok(self.driver_socket_path.clone())
    }

    async fn connect_driver(&self) -> Result<DriverStream, DriverRpcError> {
        let deadline = tokio::time::Instant::now() + DRIVER_CONNECT_MAX_WAIT;
        loop {
            #[cfg(unix)]
            let connected = DriverStream::connect(&self.driver_socket_path).await;
            #[cfg(target_os = "windows")]
            let connected = tokio::net::windows::named_pipe::ClientOptions::new()
                .open(&self.driver_socket_path);
            let error = match connected {
                Ok(stream) => return Ok(stream),
                Err(error) => error,
            };
            if !self.is_driver_alive() {
                return Err(DriverRpcError::NotDispatched(format!(
                    "Cua Driver exited before accepting a connection: {error}"
                )));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(DriverRpcError::NotDispatched(format!(
                    "Timed out connecting to Cua Driver at '{}': {error}",
                    self.driver_socket_path
                )));
            }
            tokio::time::sleep(DRIVER_CONNECT_RETRY_INTERVAL).await;
        }
    }

    async fn send_driver_request(
        &self,
        payload: &Value,
        mutation: bool,
        timeout: Duration,
    ) -> Result<Value, DriverRpcError> {
        let mut encoded = serde_json::to_string(payload).map_err(|e| {
            DriverRpcError::NotDispatched(format!("Failed to encode driver request: {e}"))
        })?;
        encoded.push('\n');
        let bytes = encoded.into_bytes();

        let mut stream = self.connect_driver().await?;
        let mut dispatched = false;
        let exchange = async {
            stream
                .write_all(&bytes)
                .await
                .map_err(|e| format!("Failed writing to Cua Driver socket: {e}"))?;
            stream
                .flush()
                .await
                .map_err(|e| format!("Failed flushing Cua Driver socket: {e}"))?;
            dispatched = true;

            let mut reader = BufReader::new(&mut stream);
            let mut buf = Vec::new();
            let n = (&mut reader)
                .take((MAX_CUA_DRIVER_RESPONSE_BYTES + 1) as u64)
                .read_until(b'\n', &mut buf)
                .await
                .map_err(|e| format!("Failed reading Cua Driver response: {e}"))?;
            if n == 0 {
                return Err("Cua Driver closed the connection before replying.".to_string());
            }
            if buf.len() > MAX_CUA_DRIVER_RESPONSE_BYTES && !buf.ends_with(b"\n") {
                return Err("Cua Driver response exceeded its byte budget.".to_string());
            }
            let text = String::from_utf8(buf)
                .map_err(|_| "Cua Driver returned non-UTF-8 output.".to_string())?;
            serde_json::from_str::<Value>(text.trim())
                .map_err(|e| format!("Cua Driver returned invalid JSON: {e}"))
        };

        match tokio::time::timeout(timeout, exchange).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(message)) => {
                if mutation && dispatched {
                    Err(DriverRpcError::DispatchedUnknown(message))
                } else {
                    Err(DriverRpcError::NotDispatched(message))
                }
            }
            Err(_) => {
                let message =
                    "Cua Driver request timed out; do not replay an uncertain action.".to_string();
                if mutation && dispatched {
                    Err(DriverRpcError::DispatchedUnknown(message))
                } else {
                    Err(DriverRpcError::NotDispatched(message))
                }
            }
        }
    }

    async fn ensure_driver_ready_and_handshaken(&self) -> Result<(), DriverRpcError> {
        self.ensure_driver_started()
            .map_err(DriverRpcError::NotDispatched)?;
        let already_handshaken = self
            .control
            .lock()
            .ok()
            .map(|ctrl| ctrl.metadata.handshaken)
            .unwrap_or(false);
        if already_handshaken {
            return Ok(());
        }
        let reply = self
            .send_driver_request(
                &json!({ "method": "metadata" }),
                false,
                Duration::from_secs(10),
            )
            .await?;
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = reply
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Cua Driver metadata handshake failed.");
            return Err(DriverRpcError::NotDispatched(err.to_string()));
        }
        let result = reply.get("result").unwrap_or(&Value::Null);
        let native_revision = result.get("saint_native_revision").and_then(Value::as_u64);
        let browser_input_control = result
            .get("saint_browser_input_control")
            .map(|v| v.as_u64() == Some(1) || v.as_bool() == Some(true))
            .unwrap_or(false);
        let reported_pid = result
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let expected_pid = self.current_driver_pid();
        let matches_release = result.get("driver_version").and_then(Value::as_str)
            == Some(DRIVER_VERSION)
            && is_built_in_revision(native_revision, cfg!(target_os = "windows"))
            && result.get("embedded").and_then(Value::as_bool) == Some(true)
            && reported_pid.is_some()
            && (expected_pid.is_none() || expected_pid == reported_pid);
        if !matches_release {
            self.retire_driver_child();
            return Err(DriverRpcError::NotDispatched(
                "The running Cua Driver is not the one this version of Saint was built with."
                    .to_string(),
            ));
        }
        if let Ok(mut ctrl) = self.control.lock() {
            ctrl.metadata.handshaken = true;
            ctrl.metadata.native_revision = native_revision;
            ctrl.metadata.browser_input_control = browser_input_control;
            ctrl.metadata.driver_pid = reported_pid;
        }
        Ok(())
    }

    fn build_reply(
        &self,
        ok: bool,
        result: Option<Value>,
        error: Option<String>,
        effect: Option<&str>,
    ) -> String {
        let (
            desktop_epoch,
            desktop_pauses,
            desktop_interruptions,
            native_revision,
            browser_input_control,
        ) = match self.control.lock() {
            Ok(ctrl) => (
                ctrl.desktop_epoch,
                ctrl.desktop_pauses.iter().cloned().collect::<Vec<_>>(),
                ctrl.desktop_interruptions,
                ctrl.metadata.native_revision,
                ctrl.metadata.browser_input_control,
            ),
            Err(_) => (0, Vec::new(), 0, None, false),
        };
        let mut obj = serde_json::Map::new();
        obj.insert("ok".to_string(), Value::Bool(ok));
        obj.insert(
            "hostPlatform".to_string(),
            Value::String(host_platform().to_string()),
        );
        obj.insert("desktopEpoch".to_string(), json!(desktop_epoch));
        obj.insert("desktopPauses".to_string(), json!(desktop_pauses));
        obj.insert(
            "desktopInterruptions".to_string(),
            json!(desktop_interruptions),
        );
        if let Some(rev) = native_revision {
            obj.insert("driverNativeRevision".to_string(), json!(rev));
        }
        if browser_input_control {
            obj.insert("driverBrowserInputControl".to_string(), Value::Bool(true));
        }
        if let Some(res) = result {
            obj.insert("result".to_string(), res);
        }
        if let Some(err) = error {
            obj.insert("error".to_string(), Value::String(err));
        }
        if let Some(eff) = effect {
            obj.insert("effect".to_string(), Value::String(eff.to_string()));
        }
        Value::Object(obj).to_string()
    }

    fn update_preview_target_and_emit(&self, parsed: &Value, driver_result: &Value) {
        let args = parsed.get("args");
        let thread_id = parsed
            .get("task")
            .and_then(|t| t.get("threadId"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let candidate_window_id = args
            .and_then(|a| a.get("window_id"))
            .and_then(Value::as_u64)
            .or_else(|| {
                driver_result
                    .get("structuredContent")
                    .and_then(|s| s.get("window_id"))
                    .and_then(Value::as_u64)
            });
        let effective_window_id = if let Some(wid) = candidate_window_id {
            if let Ok(mut ctrl) = self.control.lock() {
                ctrl.preview_target = Some(PreviewTarget {
                    window_id: wid,
                    thread_id,
                });
            }
            Some(wid)
        } else {
            self.control
                .lock()
                .ok()
                .and_then(|ctrl| ctrl.preview_target.as_ref().map(|t| t.window_id))
        };

        if let Some(jpeg) = extract_jpeg_from_driver_result(driver_result) {
            self.emit_preview_frame(effective_window_id.unwrap_or(0), jpeg);
        }
    }

    /// The panel that covers a window while it is brought forward exists only on
    /// macOS and is not part of this build. Releasing answers in every state, so
    /// that a caller can always finish its cleanup.
    fn handle_shield_request(&self, request: &Value) -> String {
        let shield_id = request
            .pointer("/args/shield_id")
            .and_then(Value::as_str)
            .filter(|id| is_valid_shield_id(id));
        let action = request.pointer("/args/action").and_then(Value::as_str);
        match (action, shield_id) {
            (Some("release_all"), _) => {
                self.build_reply(true, Some(json!({ "released": 0 })), None, None)
            }
            (Some("release"), Some(_)) => self.build_reply(true, None, None, None),
            (Some("engage"), Some(_)) => {
                self.not_dispatched("The activation shield is not available in this build.")
            }
            _ => self.not_dispatched("Invalid shield request."),
        }
    }

    /// Asks the driver to release every key and button it holds. Without its
    /// confirmation no further input is allowed until the app restarts.
    async fn interrupt_driver_input(&self) -> Result<(), String> {
        let _only_one = self.interrupting.lock().await;
        if !self.is_driver_alive() {
            return Ok(());
        }
        let Some(pid) = self.current_driver_pid() else {
            return Ok(());
        };
        if self.ends_to_stop() {
            // Without an action under way there is nothing to stop.
            let acting = self.control.lock().is_ok_and(|ctrl| ctrl.unanswered_input);
            if acting {
                self.end_driver_with_its_input().await;
            }
            return Ok(());
        }
        let request = json!({ "method": "interrupt_input", "args": { "expected_pid": pid } });
        if let Ok(reply) = self
            .send_driver_request(&request, false, DRIVER_CANCEL_TIMEOUT)
            .await
        {
            if input_is_released(&reply, pid, "input_admission_open") {
                if let Ok(mut ctrl) = self.control.lock() {
                    if let Some(epoch) =
                        reply.pointer("/result/input_epoch").and_then(Value::as_u64)
                    {
                        ctrl.metadata.input_epoch = epoch;
                    }
                    ctrl.input_cleanup_pending = false;
                }
                return Ok(());
            }
        }
        self.retire_driver_after_release(pid).await
    }

    /// Replaces a driver that no longer answers as it should.
    async fn retire_driver(&self) -> Result<(), String> {
        let _only_one = self.interrupting.lock().await;
        match self.current_driver_pid().filter(|_| self.is_driver_alive()) {
            Some(pid) => self.retire_driver_after_release(pid).await,
            None => {
                self.retire_driver_child();
                Ok(())
            }
        }
    }

    /// A driver that may still hold input is never killed and replaced: the held
    /// key would outlive it.
    async fn retire_driver_after_release(&self, pid: u32) -> Result<(), String> {
        if self.ends_to_stop() {
            self.end_driver_with_its_input().await;
            return Ok(());
        }
        let request = json!({ "method": "cancel_input", "args": { "expected_pid": pid } });
        let problem = match self
            .send_driver_request(&request, false, DRIVER_CANCEL_TIMEOUT)
            .await
        {
            Ok(reply) if input_is_released(&reply, pid, "input_admission_closed") => {
                self.retire_driver_child();
                return Ok(());
            }
            Ok(_) => "Cua Driver did not confirm input release cleanup; Computer admission is closed until Saint restarts.".to_string(),
            Err(DriverRpcError::NotDispatched(error) | DriverRpcError::DispatchedUnknown(error)) => {
                if !self.is_driver_alive() {
                    self.retire_driver_child();
                    return Ok(());
                }
                error
            }
        };
        if let Ok(mut ctrl) = self.control.lock() {
            ctrl.admission_closed = true;
            ctrl.admission_closed_reason = Some(problem.clone());
        }
        Err(problem)
    }

    /// Whether the running driver cannot stop an action itself, as the published one cannot.
    fn ends_to_stop(&self) -> bool {
        self.control
            .lock()
            .is_ok_and(|ctrl| ctrl.metadata.handshaken && ctrl.metadata.native_revision.is_none())
    }

    /// Ends the driver in the middle of its action. What it may hold down outlives it, so the
    /// host lets go of that itself; the next call starts a new driver.
    async fn end_driver_with_its_input(&self) {
        let child = self
            .driver_child
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(mut child) = child {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(DRIVER_CANCEL_TIMEOUT, child.wait()).await;
        }
        #[cfg(target_os = "windows")]
        windows_input::release_held();
        if let Ok(mut ctrl) = self.control.lock() {
            ctrl.metadata = DriverMetadataState::default();
            ctrl.unanswered_input = false;
        }
    }

    fn retire_driver_child(&self) {
        if let Ok(mut guard) = self.driver_child.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.start_kill();
            }
        }
        if let Ok(mut ctrl) = self.control.lock() {
            ctrl.metadata = DriverMetadataState::default();
        }
    }

    pub async fn handle_socket_json_line(
        self: &Arc<Self>,
        expected_capability: &str,
        raw_line: &str,
    ) -> String {
        let Ok(parsed) = serde_json::from_str::<Value>(raw_line.trim()) else {
            return self.build_reply(
                false,
                None,
                Some("Invalid computer request.".to_string()),
                Some("not-dispatched"),
            );
        };

        let supplied_cap = parsed
            .get("capability")
            .and_then(Value::as_str)
            .unwrap_or("");
        if expected_capability.len() < 32
            || !constant_time_eq(supplied_cap.as_bytes(), expected_capability.as_bytes())
        {
            return self.build_reply(
                false,
                None,
                Some("Computer host authority is required.".to_string()),
                Some("not-dispatched"),
            );
        }

        let task = match Task::parse(&parsed) {
            Ok(task) => task,
            Err(error) => return self.not_dispatched(error),
        };
        const NO_TASK: &str = "Computer task attribution is required.";
        match (parsed.get("method").and_then(Value::as_str), task) {
            (Some("stop"), task) => self.handle_stop(task.as_ref()).await,
            (Some("end_task"), Some(task)) => {
                self.end_task(&task).await;
                self.build_reply(true, None, None, None)
            }
            (Some("end_browser_thread"), Some(task)) => self.end_browser_thread(&task).await,
            (Some("end_task" | "end_browser_thread"), None) => self.not_dispatched(NO_TASK),
            (Some("shield"), _) => self.handle_shield_request(&parsed),
            (Some("probe"), _) => {
                if !self.external_driver_socket && !Self::resolve_driver_binary_path().is_file() {
                    return self.not_dispatched(DRIVER_MISSING);
                }
                self.build_reply(
                    true,
                    Some(json!({ "version": DRIVER_VERSION, "running": self.is_driver_alive() })),
                    None,
                    None,
                )
            }
            (Some("setup"), _) => self.handle_setup().await,
            (Some("call"), task) => self.handle_call(&parsed, task).await,
            _ => self.not_dispatched("Unsupported computer host request."),
        }
    }

    /// Asks the system for the permissions Computer needs. Only macOS has such prompts.
    async fn handle_setup(&self) -> String {
        if !cfg!(target_os = "macos") {
            return self.not_dispatched(SETUP_UNAVAILABLE);
        }
        if let Err(
            DriverRpcError::NotDispatched(error) | DriverRpcError::DispatchedUnknown(error),
        ) = self.ensure_driver_ready_and_handshaken().await
        {
            return self.not_dispatched(error);
        }
        let request = json!({
            "method": "call",
            "name": "check_permissions",
            "args": { "prompt": true },
        });
        match self
            .send_driver_request(&request, false, DRIVER_REQUEST_TIMEOUT)
            .await
        {
            Ok(reply) => self.relay(&reply),
            Err(error) => self.driver_error(error),
        }
    }

    pub fn start_host_socket_server(self: &Arc<Self>, shared_capability: String) {
        if self.socket_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let host = Arc::clone(self);
        let socket_path = self.socket_path.clone();

        tauri::async_runtime::spawn(async move {
            #[cfg(target_os = "windows")]
            {
                use tokio::net::windows::named_pipe::ServerOptions;
                let mut first = true;
                loop {
                    let mut opts = ServerOptions::new();
                    if first {
                        opts.first_pipe_instance(true);
                        first = false;
                    }
                    let server = match opts.create(&socket_path) {
                        Ok(s) => s,
                        Err(err) => {
                            eprintln!(
                                "[saint-desktop-rust] Failed to create CUA host pipe {socket_path}: {err}"
                            );
                            break;
                        }
                    };
                    if server.connect().await.is_err() {
                        break;
                    }
                    let host_conn = Arc::clone(&host);
                    let cap_conn = shared_capability.clone();
                    tauri::async_runtime::spawn(async move {
                        let (read_half, mut write_half) = tokio::io::split(server);
                        let mut reader = BufReader::new(read_half);
                        loop {
                            let mut buf = Vec::new();
                            let n = match (&mut reader)
                                .take((MAX_CUA_SOCKET_LINE_BYTES + 1) as u64)
                                .read_until(b'\n', &mut buf)
                                .await
                            {
                                Ok(n) => n,
                                Err(_) => break,
                            };
                            if n == 0
                                || (buf.len() > MAX_CUA_SOCKET_LINE_BYTES && !buf.ends_with(b"\n"))
                            {
                                break;
                            }
                            let Ok(line) = String::from_utf8(buf) else {
                                break;
                            };
                            if line.trim().is_empty() {
                                continue;
                            }
                            let response =
                                host_conn.handle_socket_json_line(&cap_conn, &line).await;
                            if write_half
                                .write_all(format!("{response}\n").as_bytes())
                                .await
                                .is_err()
                                || write_half.flush().await.is_err()
                            {
                                break;
                            }
                        }
                    });
                }
            }

            #[cfg(not(target_os = "windows"))]
            {
                if let Some(parent) = std::path::Path::new(&socket_path).parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::remove_file(&socket_path);
                let listener = match tokio::net::UnixListener::bind(&socket_path) {
                    Ok(l) => l,
                    Err(err) => {
                        eprintln!(
                            "[saint-desktop-rust] Failed to bind CUA host socket {socket_path}: {err}"
                        );
                        return;
                    }
                };
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &socket_path,
                        std::fs::Permissions::from_mode(0o600),
                    );
                }
                while let Ok((stream, _)) = listener.accept().await {
                    let host_conn = Arc::clone(&host);
                    let cap_conn = shared_capability.clone();
                    tauri::async_runtime::spawn(async move {
                        let (read_half, mut write_half) = stream.into_split();
                        let mut reader = BufReader::new(read_half);
                        loop {
                            let mut buf = Vec::new();
                            let n = match (&mut reader)
                                .take((MAX_CUA_SOCKET_LINE_BYTES + 1) as u64)
                                .read_until(b'\n', &mut buf)
                                .await
                            {
                                Ok(n) => n,
                                Err(_) => break,
                            };
                            if n == 0
                                || (buf.len() > MAX_CUA_SOCKET_LINE_BYTES && !buf.ends_with(b"\n"))
                            {
                                break;
                            }
                            let Ok(line) = String::from_utf8(buf) else {
                                break;
                            };
                            if line.trim().is_empty() {
                                continue;
                            }
                            let response =
                                host_conn.handle_socket_json_line(&cap_conn, &line).await;
                            if write_half
                                .write_all(format!("{response}\n").as_bytes())
                                .await
                                .is_err()
                                || write_half.flush().await.is_err()
                            {
                                break;
                            }
                        }
                    });
                }
            }
        });
    }

    /// Closes the browsers of the driver and then the driver, before the app goes.
    pub fn stop_sync(&self) {
        if self.is_driver_alive() {
            let close = async {
                let _ = tokio::time::timeout(QUIT_LIMIT, self.close_browsers()).await;
            };
            // The caller may be inside the runtime, which must not wait for itself.
            std::thread::scope(|scope| {
                let _ = scope.spawn(|| tauri::async_runtime::block_on(close)).join();
            });
        }
        self.kill_sync();
    }

    pub fn kill_sync(&self) {
        self.preview_subscribed.store(false, Ordering::SeqCst);
        if let Ok(mut ctrl) = self.control.lock() {
            ctrl.active_tasks.clear();
            ctrl.preview_target = None;
        }
        #[cfg(target_os = "linux")]
        self.escape.disarm();
        if let Some(mut c) = self.driver_child.lock().ok().and_then(|mut g| g.take()) {
            let _ = c.start_kill();
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = std::fs::remove_file(&self.socket_path);
            if !self.external_driver_socket {
                let _ = std::fs::remove_file(&self.driver_socket_path);
            }
        }
    }
}

impl Drop for CuaDriverHost {
    fn drop(&mut self) {
        self.kill_sync();
    }
}

fn extract_jpeg_from_driver_result(result: &Value) -> Option<Vec<u8>> {
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for item in content {
            if item.get("type").and_then(Value::as_str) == Some("image") {
                let mime = item.get("mimeType").and_then(Value::as_str).unwrap_or("");
                if mime.eq_ignore_ascii_case("image/jpeg") || mime.eq_ignore_ascii_case("image/jpg")
                {
                    if let Some(data) = item.get("data").and_then(Value::as_str) {
                        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) {
                            if !bytes.is_empty() {
                                return Some(bytes);
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(sc) = result.get("structuredContent").and_then(Value::as_object) {
        for key in ["jpeg_base64", "image_base64"] {
            if let Some(data) = sc.get(key).and_then(Value::as_str) {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) {
                    if !bytes.is_empty() {
                        return Some(bytes);
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn the_driver_gets_its_wayland_backend_only_in_a_wayland_session() {
        let wants = |vars: &[(&str, &str)]| {
            wants_wayland_backend(|name| {
                let found = vars.iter().find(|(key, _)| *key == name);
                found.map(|(_, value)| value.into())
            })
        };
        assert!(wants(&[
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("DISPLAY", ":0")
        ]));
        assert!(!wants(&[("DISPLAY", ":0")]));
        assert!(!wants(&[("WAYLAND_DISPLAY", "")]));
        assert!(!wants(&[
            ("WAYLAND_DISPLAY", "wayland-0"),
            (WAYLAND_BACKEND_ENV, "0")
        ]));
    }

    const CAP: &str = "0123456789abcdef0123456789abcdef";

    async fn ask(host: &Arc<CuaDriverHost>, mut request: Value) -> Value {
        request["capability"] = json!(CAP);
        serde_json::from_str(
            &host
                .handle_socket_json_line(CAP, &request.to_string())
                .await,
        )
        .unwrap()
    }

    fn call(name: &str, args: Value) -> Value {
        json!({
            "method": "call",
            "name": name,
            "args": args,
            "task": { "threadId": "t1", "turnId": "u1", "label": "Fix" },
        })
    }

    fn code(reply: &Value) -> Option<&str> {
        reply.pointer("/result/structuredContent/code")?.as_str()
    }

    #[cfg(unix)]
    struct MockDriver {
        dir: PathBuf,
        socket: String,
        received: Arc<Mutex<Vec<Value>>>,
        server: tokio::task::JoinHandle<()>,
    }

    #[cfg(unix)]
    impl MockDriver {
        /// `answer` handles what the ordinary protocol answers do not cover:
        /// `None` closes the connection without an answer.
        fn start(answer: impl Fn(&Value) -> Option<Value> + Send + Sync + 'static) -> Self {
            let dir = PathBuf::from("/tmp").join(format!(
                "sc-t-{}",
                &Uuid::new_v4().simple().to_string()[..10]
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let socket = dir.join("d.sock").to_string_lossy().into_owned();
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let received = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&received);
            let answer = Arc::new(answer);
            let server = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let (log, answer) = (Arc::clone(&log), Arc::clone(&answer));
                    tokio::spawn(async move {
                        let (read_half, mut write_half) = stream.into_split();
                        let mut reader = BufReader::new(read_half);
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let request: Value = serde_json::from_str(&line).unwrap();
                        log.lock().unwrap().push(request.clone());
                        let method = request["method"].as_str().unwrap_or_default().to_string();
                        if request["name"] == json!("clipboard_read") {
                            // Stands for an action that is still running.
                            tokio::time::sleep(Duration::from_secs(20)).await;
                        }
                        let reply = match answer(&request) {
                            Some(Value::Null) => {
                                match (method.as_str(), request["name"].as_str()) {
                                    ("metadata", _) => json!({ "ok": true, "result": {
                                    "driver_version": DRIVER_VERSION, "embedded": true, "pid": 4242,
                                    "saint_native_revision": 40, "saint_browser_input_control": 1,
                                } }),
                                    ("interrupt_input", _) => json!({ "ok": true, "result": {
                                    "pid": 4242, "input_admission_open": true,
                                    "cleanup_complete": true, "pending_input": 0, "input_epoch": 5,
                                } }),
                                    _ => {
                                        json!({ "ok": true, "result": { "structuredContent": {} } })
                                    }
                                }
                            }
                            Some(reply) => reply,
                            None => return,
                        };
                        let _ = write_half.write_all(format!("{reply}\n").as_bytes()).await;
                        if method == "session_begin" {
                            // The driver keeps this connection open for the session's life.
                            let _ = reader.read_line(&mut line).await;
                        }
                    });
                }
            });
            Self {
                dir,
                socket,
                received,
                server,
            }
        }

        fn host(&self) -> Arc<CuaDriverHost> {
            let mut paths = SaintPaths::resolve();
            paths.agent_cursor_preference_path = self.dir.join("cursor.json");
            let host =
                CuaDriverHost::with_external_driver_socket(paths, self.socket.clone(), Some(4242));
            host.test_stop_key.store(true, Ordering::SeqCst);
            Arc::new(host)
        }

        fn calls(&self, name: &str) -> Vec<Value> {
            let received = self.received.lock().unwrap();
            received
                .iter()
                .filter(|r| r["name"] == json!(name))
                .cloned()
                .collect()
        }
    }

    #[cfg(unix)]
    impl Drop for MockDriver {
        fn drop(&mut self) {
            self.server.abort();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[tokio::test]
    async fn handles_cua_host_socket_requests_and_auth() {
        let host = Arc::new(CuaDriverHost::new(SaintPaths::resolve()));
        let denied: Value = serde_json::from_str(
            &host
                .handle_socket_json_line(CAP, r#"{"method":"stop","capability":"wrong"}"#)
                .await,
        )
        .unwrap();
        assert_eq!(denied["ok"], false);
        assert_eq!(denied["effect"], "not-dispatched");

        let stopped = ask(&host, json!({ "method": "stop" })).await;
        assert_eq!(stopped["ok"], true);
        assert_eq!(stopped["desktopEpoch"], 1);
        assert_eq!(stopped["hostPlatform"], host_platform());

        for request in [
            json!({ "method": "browser_control" }),
            json!({ "method": "call", "name": "run_shell", "args": {} }),
            json!({ "method": "end_task" }),
            json!({ "method": "stop", "task": { "threadId": 5 } }),
            json!({ "method": "call", "name": "browser_click", "args": {} }),
        ] {
            let reply = ask(&host, request.clone()).await;
            assert_eq!(reply["ok"], false, "{request}");
            assert_eq!(reply["effect"], "not-dispatched", "{request}");
        }
    }

    #[tokio::test]
    async fn never_claims_a_shield_or_a_clipboard_it_does_not_have() {
        let host = Arc::new(CuaDriverHost::new(SaintPaths::resolve()));
        let shield = |args: Value| json!({ "method": "shield", "args": args });
        let engaged = ask(
            &host,
            shield(json!({ "action": "engage", "shield_id": "s1" })),
        )
        .await;
        assert_eq!(engaged["ok"], false);
        let released = ask(&host, shield(json!({ "action": "release_all" }))).await;
        assert_eq!(released["result"]["released"], 0);
        let restored = ask(
            &host,
            call(
                "clipboard_write",
                json!({ "restore_token": Uuid::new_v4().to_string() }),
            ),
        )
        .await;
        assert_eq!(restored["ok"], false);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_calls_in_the_sessions_of_their_task() {
        let driver = MockDriver::start(|_| Some(Value::Null));
        let host = driver.host();
        assert_eq!(
            ask(&host, call("get_window_state", json!({ "window_id": 7 }))).await["ok"],
            true
        );
        assert_eq!(
            ask(&host, call("get_browser_state", json!({}))).await["ok"],
            true
        );
        let clicked = ask(&host, call("browser_click", json!({ "ref": "e1" }))).await;
        assert_eq!(clicked["ok"], true, "{clicked}");

        assert_eq!(
            driver.calls("get_window_state")[0]["args"]["session"],
            "agent·Fix·t1"
        );
        let browser = &driver.calls("browser_click")[0];
        assert_eq!(browser["args"]["session"], "saint-browser-t1");
        assert!(browser["session_id"]
            .as_str()
            .unwrap()
            .starts_with("saint-transport-"));
        assert_eq!(browser["expected_input_epoch"], 0);

        let ended = ask(
            &host,
            json!({ "method": "end_browser_thread", "task": { "threadId": "t1" } }),
        )
        .await;
        assert_eq!(ended["ok"], true);
        assert_eq!(
            driver.calls("end_session")[0]["args"]["session"],
            "saint-browser-t1"
        );
        // The next call opens the ended session again.
        ask(&host, call("get_browser_state", json!({}))).await;
        assert!(driver
            .calls("start_session")
            .iter()
            .any(|start| start["args"]["session"] == json!("saint-browser-t1")));
    }

    #[cfg(unix)]
    #[test]
    fn only_old_sockets_that_nobody_listens_to_are_swept() {
        let folder = std::env::temp_dir().join(format!("sweep-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&folder).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(120);
        let socket = |name: &str, is_old: bool| {
            let path = folder.join(name);
            let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
            if is_old {
                let at = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
                let since = old.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as _;
                let time = libc::timeval {
                    tv_sec: since,
                    tv_usec: 0,
                };
                assert_eq!(
                    unsafe { libc::utimes(at.as_ptr(), [time, time].as_ptr()) },
                    0
                );
            }
            listener
        };
        drop(socket("h-aaaaaaaaaaaa.sock", true));
        drop(socket("h-bbbbbbbbbbbb.sock", false));
        drop(socket("h-other.sock", true));
        drop(socket("d-aaaaaaaaaaaa.sock", true));
        let _running = socket("h-cccccccccccc.sock", true);
        sweep_dead_sockets(&folder.join("h-dddddddddddd.sock"));
        let mut left: Vec<_> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let kept = [
            "d-aaaaaaaaaaaa.sock",
            "h-bbbbbbbbbbbb.sock",
            "h-cccccccccccc.sock",
            "h-other.sock",
        ];
        assert_eq!(left, kept);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// Every read of a page replaces the refs of its session, so the picture for the chat must
    /// not be read in the session of the agent.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_preview_reads_a_page_in_a_session_of_its_own() {
        let driver = MockDriver::start(|_| Some(Value::Null));
        let host = driver.host();
        ask(&host, call("get_browser_state", json!({}))).await;
        let mut preview = call("get_browser_state", json!({ "include_screenshot": true }));
        preview["preview"] = json!(true);
        assert_eq!(ask(&host, preview.clone()).await["ok"], true);
        let sessions = |name: &str| -> Vec<Value> {
            let calls = driver.calls(name);
            calls
                .iter()
                .map(|call| call["args"]["session"].clone())
                .collect()
        };
        assert_eq!(
            sessions("get_browser_state"),
            ["saint-browser-t1", "saint-browser-preview-t1"]
        );
        // Only a read may ask for it: an action always runs where the agent got its refs.
        let mut click = call("browser_click", json!({ "ref": "e1" }));
        click["preview"] = json!(true);
        ask(&host, click).await;
        assert_eq!(sessions("browser_click"), ["saint-browser-t1"]);

        let end = json!({ "method": "end_browser_thread", "task": { "threadId": "t1" } });
        assert_eq!(ask(&host, end).await["ok"], true);
        assert_eq!(
            sessions("end_session"),
            ["saint-browser-preview-t1", "saint-browser-t1"]
        );
        ask(&host, preview).await;
        assert!(sessions("start_session").contains(&json!("saint-browser-preview-t1")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stopped_turn_ends_its_running_action_and_a_later_turn_may_act() {
        let driver = MockDriver::start(|_| Some(Value::Null));
        let host = driver.host();
        let running = {
            let host = Arc::clone(&host);
            tokio::spawn(async move { ask(&host, call("clipboard_read", json!({}))).await })
        };
        while driver.calls("clipboard_read").is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let stopped = ask(
            &host,
            json!({ "method": "stop", "task": { "threadId": "t1", "turnId": "u1" } }),
        )
        .await;
        assert_eq!(stopped["result"]["stop_scope"], "generation");
        let cut_short = running.await.unwrap();
        assert_eq!(cut_short["effect"], "dispatched-unknown");

        let again = ask(&host, call("get_window_state", json!({}))).await;
        assert!(again["error"]
            .as_str()
            .unwrap()
            .contains("The user stopped"));
        let mut next = call("browser_click", json!({}));
        next["task"]["turnId"] = json!("u2");
        assert_eq!(ask(&host, next).await["ok"], true);
        assert_eq!(driver.calls("browser_click")[0]["expected_input_epoch"], 5);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn after_the_stop_key_or_a_lock_an_agent_must_look_again() {
        let driver = MockDriver::start(|request| {
            Some(if request["name"] == json!("get_browser_state") {
                json!({ "ok": true, "result": { "structuredContent": {
                    "status": "ok", "mode": "snapshot", "target_id": "a", "tab_id": "b",
                    "snapshot_id": "p1", "refs": [],
                } } })
            } else {
                Value::Null
            })
        });
        let host = driver.host();
        let page = json!({ "target_id": "a", "tab_id": "b" });
        assert_eq!(
            code(&ask(&host, call("browser_click", page.clone())).await),
            None
        );

        host.pause_desktop("screen-lock");
        let locked = ask(&host, call("get_browser_state", page.clone())).await;
        assert_eq!(code(&locked), Some("computer_input_paused"));
        assert_eq!(locked["desktopPauses"], json!(["screen-lock"]));
        assert_eq!(locked["desktopInterruptions"], 1);
        host.resume_desktop("screen-lock");

        let blind = ask(&host, call("browser_click", page.clone())).await;
        assert_eq!(code(&blind), Some("computer_input_paused"));
        let mut look = call("get_browser_state", page.clone());
        ask(&host, look.clone()).await;
        let unseen = ask(&host, call("browser_click", page.clone())).await;
        assert_eq!(
            code(&unseen),
            Some("computer_input_paused"),
            "the model did not see it"
        );
        look["modelObservation"] = json!(true);
        ask(&host, look.clone()).await;
        assert_eq!(
            code(&ask(&host, call("browser_click", page.clone())).await),
            None
        );

        host.emergency_stop();
        ask(&host, look).await;
        let cooling = ask(&host, call("browser_click", page)).await;
        assert_eq!(code(&cooling), Some("computer_input_paused"));
        assert!(
            cooling["result"]["structuredContent"]["wait_seconds"]
                .as_f64()
                .unwrap()
                > 0.0
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn browser_actions_need_a_working_stop_key() {
        let driver = MockDriver::start(|_| Some(Value::Null));
        let host = driver.host();
        host.test_stop_key.store(false, Ordering::SeqCst);
        std::env::remove_var("XDG_SESSION_TYPE");
        std::env::remove_var("WAYLAND_DISPLAY");
        let refused = ask(&host, call("browser_click", json!({}))).await;
        assert_eq!(code(&refused), Some("input_monitor_unavailable"));
        assert!(driver.calls("browser_click").is_empty());
        assert_eq!(
            ask(&host, call("get_browser_state", json!({}))).await["ok"],
            true
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_the_driver_ended_is_opened_again_once() {
        let ended = Arc::new(AtomicBool::new(false));
        let driver = MockDriver::start(move |request| {
            Some(
                if request["name"] == json!("get_browser_state")
                    && !ended.swap(true, Ordering::SeqCst)
                {
                    json!({ "ok": true, "result": { "isError": true, "structuredContent": { "code": "session_ended" } } })
                } else {
                    Value::Null
                },
            )
        });
        let host = driver.host();
        let reply = ask(&host, call("get_browser_state", json!({}))).await;
        assert_eq!(reply["result"]["isError"], Value::Null, "{reply}");
        assert_eq!(driver.calls("get_browser_state").len(), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn closes_admission_when_a_driver_does_not_confirm_the_release_of_input() {
        let driver = MockDriver::start(|request| match request["method"].as_str() {
            Some("call") if request["name"] == json!("browser_click") => None,
            Some("interrupt_input" | "cancel_input") => {
                Some(json!({ "ok": true, "result": { "pid": 4242, "pending_input": 1 } }))
            }
            _ => Some(Value::Null),
        });
        let host = driver.host();
        let dropped = ask(&host, call("browser_click", json!({}))).await;
        assert_eq!(dropped["ok"], false);
        assert_eq!(dropped["effect"], "dispatched-unknown");
        let refused = ask(&host, call("browser_click", json!({}))).await;
        assert_eq!(refused["ok"], false);
        assert_eq!(refused["effect"], "not-dispatched");
        assert_eq!(driver.calls("browser_click").len(), 1);
        let stopped = ask(&host, json!({ "method": "stop" })).await;
        assert_eq!(stopped["effect"], "dispatched-unknown");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shows_the_window_an_agent_looks_at_in_the_preview() {
        let jpeg = vec![0xFFu8, 0xD8, 0xFF, 0xD9];
        let encoded = base64::engine::general_purpose::STANDARD.encode(&jpeg);
        let driver = MockDriver::start(move |request| {
            Some(if request["name"] == json!("get_window_state") {
                json!({ "ok": true, "result": {
                    "content": [{ "type": "image", "mimeType": "image/jpeg", "data": encoded }],
                    "structuredContent": { "window_id": 77 },
                } })
            } else {
                Value::Null
            })
        });
        let host = driver.host();
        let frames = Arc::new(Mutex::new(Vec::new()));
        host.attach_test_preview_sink(Arc::clone(&frames));
        host.preview_subscribed.store(true, Ordering::SeqCst);
        ask(&host, call("get_window_state", json!({ "window_id": 77 }))).await;
        let frames = frames.lock().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!((frames[0].window_id, frames[0].seq), (77, 1));
        assert_eq!(frames[0].jpeg, jpeg);
    }

    /// Drives a real headless browser through the bundled driver. It needs a
    /// browser and a plain X11 display, so it runs on request:
    /// `SAINT_CUA_LIVE=1 xvfb-run cargo test --lib live_ -- --ignored`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "needs the bundled driver, a browser and an X11 display"]
    async fn live_driver_opens_a_page_in_a_headless_browser() {
        let state = PathBuf::from("/tmp").join(format!(
            "sc-live-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&state).unwrap();
        let mut paths = SaintPaths::resolve();
        paths.state_dir = state.clone();
        paths.agent_cursor_preference_path = state.join("cursor.json");
        let host = Arc::new(CuaDriverHost::new(paths));

        let permissions = ask(&host, call("check_permissions", json!({}))).await;
        eprintln!("permissions => {permissions}");
        assert_eq!(permissions["ok"], true);
        assert_eq!(permissions["driverNativeRevision"], DRIVER_NATIVE_REVISION);
        assert_eq!(permissions["driverBrowserInputControl"], true);
        let windows = ask(&host, call("list_windows", json!({}))).await;
        eprintln!("windows => {windows}");
        assert_eq!(windows["ok"], true);
        assert_eq!(
            code(&ask(&host, call("click", json!({ "x": 1, "y": 1 }))).await),
            Some("linux_background_unavailable")
        );

        let prepared = ask(
            &host,
            call(
                "browser_prepare",
                json!({ "allow_launch": true, "profile": { "mode": "isolated_new" } }),
            ),
        )
        .await;
        eprintln!("prepare => {prepared}");
        assert_eq!(prepared["ok"], true);
        assert_ne!(prepared["result"]["isError"], true);
        let stopped = ask(&host, json!({ "method": "stop" })).await;
        assert_eq!(stopped["ok"], true, "{stopped}");
        let ended = ask(
            &host,
            json!({ "method": "end_browser_thread", "task": { "threadId": "t1" } }),
        )
        .await;
        assert_eq!(ended["ok"], true, "{ended}");

        // Quitting the app leaves none of its hidden browsers running.
        let prepared = ask(
            &host,
            json!({
                "method": "call", "name": "browser_prepare", "task": { "threadId": "t2" },
                "args": { "allow_launch": true, "profile": { "mode": "isolated_new" } },
            }),
        )
        .await;
        let pid = prepared["result"]["structuredContent"]["prepared_pid"].as_i64();
        let pid = pid.unwrap_or_else(|| panic!("{prepared}")) as i32;
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
        host.stop_sync();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let left = unsafe { libc::kill(pid, 0) } == 0;
        if left {
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        let _ = std::fs::remove_dir_all(&state);
        assert!(!left, "the browser {pid} outlived the app");
    }

    /// Presses and fills the controls of real GTK and Qt apps through the whole host.
    /// `scripts/test-linux-access.sh` runs it in a desktop session of its own.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "needs a desktop session; run scripts/test-linux-access.sh"]
    async fn live_accessibility_acts_on_real_apps() {
        struct App(i32, PathBuf);
        impl Drop for App {
            fn drop(&mut self) {
                unsafe { libc::kill(self.0, libc::SIGKILL) };
            }
        }
        impl App {
            fn log(&self) -> Vec<String> {
                let text = std::fs::read_to_string(&self.1).unwrap_or_default();
                text.lines().map(ToString::to_string).collect()
            }
        }

        let state = PathBuf::from("/tmp").join(format!(
            "sc-access-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&state).unwrap();
        let probe = state.join("probe.py");
        std::fs::write(&probe, include_str!("cua_host/linux_access_probe.py")).unwrap();
        // The host never acts on a child of the app, which this test stands for. A shell that
        // ends at once hands the probe over to the system.
        let start = |toolkit: &str| {
            let log = state.join(toolkit);
            let output = std::process::Command::new("sh")
                .args(["-c", "python3 \"$@\" >/dev/null 2>&1 & echo $!", "sh"])
                .arg(&probe)
                .arg(toolkit)
                .arg(&log)
                .output()
                .unwrap();
            let pid = String::from_utf8(output.stdout).unwrap();
            App(pid.trim().parse().unwrap(), log)
        };
        let mut paths = SaintPaths::resolve();
        paths.state_dir = state.clone();
        paths.agent_cursor_preference_path = state.join("cursor.json");
        let host = Arc::new(CuaDriverHost::new(paths));
        for toolkit in ["gtk", "qt"] {
            let app = start(toolkit);
            let title = format!("Saint probe {toolkit}");
            let window = {
                let mut found = None;
                for _ in 0..50 {
                    let list = ask(&host, call("list_windows", json!({}))).await;
                    let rows = list["result"]["structuredContent"]["windows"].clone();
                    found = rows.as_array().and_then(|rows| {
                        // The desktop's own hidden surfaces are not windows.
                        assert!(rows.iter().all(|row| row["app_name"] != "kwin"), "{rows:?}");
                        rows.iter()
                            .find(|row| row["title"] == json!(title))
                            .cloned()
                    });
                    if found.is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                found.expect("the probe shows a window")
            };
            let target = json!({ "pid": window["pid"], "window_id": window["window_id"] });
            let with = |more: Value| {
                let mut args = target.clone();
                args.as_object_mut()
                    .unwrap()
                    .extend(more.as_object().unwrap().clone());
                args
            };
            let read = || async {
                let args = with(json!({
                    "include_screenshot": false, "include_accessibility_tree": true,
                }));
                let reply = ask(&host, call("get_window_state", args)).await;
                reply["result"]["structuredContent"]["elements"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{reply}"))
                    .clone()
            };
            let find = |elements: &[Value], label: &str| {
                let found = elements.iter().find(|e| e["label"] == json!(label));
                found
                    .unwrap_or_else(|| panic!("{label} in {elements:?}"))
                    .clone()
            };
            let press =
                |element: &Value| ask(&host, call("click", with(json!({ "ref": element["ref"] }))));
            let fill = |element: &Value, value: &str| {
                let args = with(json!({ "ref": element["ref"], "value": value }));
                ask(&host, call("set_value", args))
            };
            let effect = |reply: &Value| reply["result"]["structuredContent"]["effect"].clone();

            let elements = read().await;
            eprintln!("{toolkit}: {}", json!(elements));
            assert!(!json!(elements).to_string().contains("hunter2"));

            let filled = fill(&find(&elements, "Title"), "Xin chào ✓").await;
            assert_eq!(effect(&filled), "verified", "{filled}");
            assert_eq!(find(&read().await, "Title")["value"], "Xin chào ✓");

            let remember = find(&elements, "Remember");
            assert_eq!(remember["selected"], false);
            let pressed = press(&remember).await;
            assert_eq!(effect(&pressed), "verified", "{pressed}");
            assert_eq!(find(&read().await, "Remember")["selected"], true);

            let save = find(&elements, "Save");
            assert_eq!(effect(&press(&save).await), "dispatched-unknown");
            tokio::time::sleep(Duration::from_millis(200)).await;
            // The same button now deletes. The old reference must not press it.
            assert_eq!(code(&press(&save).await), Some("stale_ref"));

            // The driver's own check looks at the same window.
            let expect = with(json!({ "expect": [{ "element": {
                "selector": { "label_contains": "Remember" }, "exists": true, "selected": true,
            } }] }));
            let checked = ask(&host, call("verify_state", expect)).await;
            let checked = &checked["result"]["structuredContent"];
            assert_eq!(checked["status"], "satisfied", "{checked}");

            let password = find(&elements, "Password");
            assert_eq!(password.get("ref"), None, "{password}");
            let guessed = with(json!({ "ref": "0000000000000000", "value": "x" }));
            let guessed = ask(&host, call("set_value", guessed)).await;
            assert_eq!(code(&guessed), Some("stale_ref"));

            if toolkit == "gtk" {
                assert_eq!(find(&elements, "Locked").get("ref"), None);
                assert!(elements.iter().all(|e| e["label"] != "Hidden"));
                let volume = fill(&find(&elements, "Volume"), "40").await;
                assert_eq!(effect(&volume), "verified", "{volume}");
                press(&find(&elements, "Ask")).await;
                tokio::time::sleep(Duration::from_millis(400)).await;
                // The dialog has to be answered first.
                assert_eq!(code(&press(&remember).await), Some("blocked_by_dialog"));
                let list = ask(&host, call("list_windows", json!({}))).await;
                let rows = &list["result"]["structuredContent"]["windows"];
                let rows = rows.as_array().unwrap();
                let same = rows
                    .iter()
                    .find(|row| row["window_id"] == window["window_id"]);
                assert_eq!(same.unwrap()["title"], json!(title), "{rows:?}");

                let dialog = rows.iter().find(|row| row["title"] == "Question").unwrap();
                let in_dialog = |more: Value| {
                    let mut args = more;
                    args["pid"] = dialog["pid"].clone();
                    args["window_id"] = dialog["window_id"].clone();
                    args
                };
                let args = in_dialog(json!({ "include_screenshot": false }));
                let shown = ask(&host, call("get_window_state", args)).await;
                let shown = &shown["result"]["structuredContent"]["elements"];
                let yes = find(shown.as_array().unwrap(), "Yes");
                ask(
                    &host,
                    call("click", in_dialog(json!({ "ref": yes["ref"] }))),
                )
                .await;
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert_eq!(effect(&press(&remember).await), "verified");
                assert_eq!(effect(&press(&remember).await), "verified");

                // An app that waits inside its own click handler answers nobody.
                press(&find(&elements, "Ask and wait")).await;
                tokio::time::sleep(Duration::from_millis(300)).await;
                let silent = press(&remember).await;
                assert_eq!(code(&silent), Some("app_not_answering"), "{silent}");
            } else {
                // A menu and a list show their entries once they are open.
                let mut open = Vec::new();
                for (closed, entry) in [("File", "Export"), ("Red", "Blue")] {
                    assert!(elements.iter().all(|e| e["label"] != json!(entry)));
                    press(&find(&elements, closed)).await;
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    open.push(press(&find(&read().await, entry)).await);
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                assert!(app.log().contains(&"export".to_string()), "{open:?}");
                // Qt highlights the entry without choosing it, and that is what is said.
                assert!(!app.log().contains(&"colour Blue".to_string()));
                assert_eq!(effect(&open[1]), "dispatched-unknown", "{open:?}");
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            let log = app.log();
            eprintln!("{toolkit} log: {log:?}");
            assert_eq!(log.iter().filter(|line| *line == "save").count(), 1);
            assert!(log.contains(&"title Xin chào ✓".to_string()));
            assert!(log.contains(&"remember True".to_string()));
            assert!(!log.iter().any(|line| line == "password"));

            // A stopped turn does nothing more.
            let task = json!({ "threadId": "t1", "turnId": "u1" });
            if toolkit == "qt" {
                ask(&host, json!({ "method": "stop", "task": task })).await;
                let refused = press(&find(&elements, "Remember")).await;
                assert_eq!(refused["effect"], "not-dispatched", "{refused}");
                assert_eq!(app.log(), log);
            }
        }
        host.kill_sync();
        let _ = std::fs::remove_dir_all(&state);
    }

    /// Opens an app from the menu and uses the real pointer and keyboard on it, through the
    /// portal under Wayland and through XTEST on X11.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "needs a desktop session of its own; run scripts/test-linux-access.sh"]
    async fn live_real_input_reaches_an_app_and_stops() {
        let state = PathBuf::from("/tmp").join(format!(
            "sc-input-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&state).unwrap();
        let (probe, log) = (state.join("probe.py"), state.join("log"));
        std::fs::write(&probe, include_str!("cua_host/linux_access_probe.py")).unwrap();
        let menu = PathBuf::from(std::env::var("HOME").unwrap()).join(".local/share/applications");
        std::fs::create_dir_all(&menu).unwrap();
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=Saint Probe\nExec=python3 {} screen {}\n",
            probe.display(),
            log.display()
        );
        std::fs::write(menu.join("org.example.SaintProbe.desktop"), entry).unwrap();
        let lines = || {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            text.lines().map(ToString::to_string).collect::<Vec<_>>()
        };
        // What the app wrote since the last look.
        let seen = std::cell::Cell::new(0);
        let news = || async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            let all = lines();
            all[seen.replace(all.len())..].to_vec()
        };

        let mut paths = SaintPaths::resolve();
        paths.state_dir = state.clone();
        paths.agent_cursor_preference_path = state.join("cursor.json");
        let host = Arc::new(CuaDriverHost::new(paths));
        let opened = ask(&host, call("launch_app", json!({ "app": "saint probe" }))).await;
        assert_eq!(opened["ok"], true, "{opened}");
        let mut window = Value::Null;
        for _ in 0..60 {
            let list = ask(&host, call("list_windows", json!({}))).await;
            let rows = &list["result"]["structuredContent"]["windows"];
            let rows = rows.as_array().cloned().unwrap_or_default();
            if let Some(row) = rows.iter().find(|r| r["title"] == "Saint probe screen") {
                window = row.clone();
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!window.is_null(), "the opened app shows a window");
        tokio::time::sleep(Duration::from_millis(500)).await;

        let real = |name: &str, args: Value| {
            let mut request = call(name, args);
            request["args"]["scope"] = json!("desktop");
            request["deliveryMode"] = json!("foreground");
            ask(&host, request)
        };
        let at_window = |more: Value| {
            let mut args = more;
            args["pid"] = window["pid"].clone();
            args["window_id"] = window["window_id"].clone();
            args
        };
        let look_host = &host;
        let look = |turn: &'static str| async move {
            let mut request = call("get_desktop_state", json!({}));
            request["task"]["turnId"] = json!(turn);
            request["modelObservation"] = json!(true);
            let mut reply = ask(look_host, request).await;
            assert_eq!(reply["ok"], true, "{reply}");
            assert_ne!(reply["result"]["isError"], true, "{reply}");
            reply["result"]["structuredContent"].take()
        };
        let blind = real("click", json!({ "x": 5, "y": 5 })).await;
        assert_eq!(code(&blind), Some("screen_not_seen"), "{blind}");
        let picture = look("u1").await;
        eprintln!("picture: {picture}");
        news().await;

        let clicked = real("click", json!({ "x": 700, "y": 500 })).await;
        eprintln!("clicked: {clicked}");
        assert_ne!(clicked["result"]["isError"], true, "{clicked}");
        assert_eq!(news().await, ["press left 700 500", "release left 700 500"]);
        real("click", json!({ "x": 30, "y": 700, "button": "right" })).await;
        assert_eq!(news().await, ["press right 30 700", "release right 30 700"]);
        real("click", json!({ "x": 900, "y": 600, "count": 2 })).await;
        assert!(news().await.contains(&"double left 900 600".to_string()));
        let drag = json!({ "from_x": 600, "from_y": 300, "to_x": 800, "to_y": 450 });
        real("drag", drag).await;
        assert_eq!(news().await, ["press left 600 300", "release left 800 450"]);
        let down = json!({ "x": 700, "y": 500, "direction": "down", "amount": 3 });
        real("scroll", down).await;
        let wheel = news().await;
        let turned = |line: &String| line.rsplit(' ').next().unwrap().parse::<i32>().unwrap();
        assert_eq!(wheel.iter().map(turned).sum::<i32>(), -360, "{wheel:?}");

        real("click", json!({ "x": 200, "y": 60 })).await;
        let text = "Hello, World! {[~@#\"'\\|]}";
        let typed = real("type_text", at_window(json!({ "text": text }))).await;
        assert_eq!(typed["ok"], true, "{typed}");
        assert_eq!(news().await.last().unwrap(), &format!("title {text}"));
        let all = at_window(json!({ "key": "a", "modifiers": ["ctrl"] }));
        real("press_key", all).await;
        real("type_text", at_window(json!({ "text": "x" }))).await;
        assert_eq!(news().await.last().unwrap(), "title x");
        let accent = real("type_text", at_window(json!({ "text": "ạ" }))).await;
        assert_eq!(code(&accent), Some("character_not_on_keyboard"));

        // The keyboard goes to the password field in the middle of a text.
        let title = at_window(json!({ "text": "x" }));
        let title = title.as_object().unwrap();
        let known = host.access.keyboard_is_at(title).await.ok().unwrap();
        assert!(host.access.keyboard_stays_at(&known, title).await.is_ok());
        real("click", json!({ "x": 200, "y": 120 })).await;
        let gone = host.access.keyboard_stays_at(&known, title).await;
        assert_eq!(
            gone.err().map(|refusal| refusal.code),
            Some("protected_field")
        );
        let guessed = real("type_text", at_window(json!({ "text": "secret" }))).await;
        assert_eq!(code(&guessed), Some("protected_field"), "{guessed}");
        assert!(news().await.is_empty());

        // Qt chooses an entry by the keyboard, which accessibility alone does not do.
        real("click", json!({ "x": 200, "y": 180 })).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        for key in ["ArrowDown", "Enter"] {
            let pressed = real("press_key", at_window(json!({ "key": key }))).await;
            assert_eq!(pressed["ok"], true, "{pressed}");
        }
        assert_eq!(news().await, ["colour Blue"]);

        real("click", json!({ "x": 200, "y": 60 })).await;
        let tab = real("type_text", at_window(json!({ "text": "a\tb" }))).await;
        assert_eq!(code(&tab), Some("invalid_arguments"), "{tab}");
        news().await;
        let args = json!({ "text": "b".repeat(50) });
        let plan = linux_input::Plan::new("type_text", args.as_object().unwrap(), None);
        let (epoch, now) = (host.epoch.subscribe(), *host.epoch.borrow());
        let moved = || -> linux_input::LookResult<'_> {
            Box::pin(async { Err(admission::Refusal::new("window_not_focused", "It moved.")) })
        };
        let plan = plan.ok().unwrap();
        let end = host.real_input.run(plan, None, epoch, now, 1, &moved).await;
        assert!(matches!(end, Ok(linux_input::End::Moved(_))));
        assert_eq!(news().await.len(), 10, "nothing is typed after the look");

        // The chat's Stop ends a text half way.
        let long = "a".repeat(400);
        let (stopped, _) = tokio::join!(
            real("type_text", at_window(json!({ "text": long }))),
            async {
                tokio::time::sleep(Duration::from_millis(900)).await;
                let task = json!({ "threadId": "t1", "turnId": "u1" });
                ask(&host, json!({ "method": "stop", "task": task })).await;
            }
        );
        assert_eq!(stopped["effect"], "dispatched-unknown", "{stopped}");
        let typed = news().await.len();
        assert!((1..400).contains(&typed), "{typed}");

        // So does the person's own stop key, which the desktop hears here.
        let next = |name: &str, args: Value| {
            let mut request = call(name, args);
            request["args"]["scope"] = json!("desktop");
            request["deliveryMode"] = json!("foreground");
            request["task"]["turnId"] = json!("u2");
            ask(&host, request)
        };
        look("u2").await;
        let ready = next("click", json!({ "x": 200, "y": 60 })).await;
        assert_eq!(ready["ok"], true, "{ready}");
        let before = *host.epoch.borrow();
        let keys = if linux_input::is_wayland() {
            json!({ "key": "Escape", "modifiers": ["ctrl", "alt"] })
        } else {
            json!({ "key": "Escape" })
        };
        let plan = linux_input::Plan::new("press_key", keys.as_object().unwrap(), None);
        let plan = plan.ok().unwrap();
        let epoch = host.epoch.subscribe();
        let look = || -> linux_input::LookResult<'_> { Box::pin(async { Ok(()) }) };
        let _ = host
            .real_input
            .run(plan, None, epoch, before, 1, &look)
            .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(*host.epoch.borrow() > before, "the stop key reached Saint");
        let after = next("type_text", at_window(json!({ "text": "b" }))).await;
        assert_eq!(code(&after), Some("computer_input_paused"), "{after}");

        let pid = i32::try_from(window["pid"].as_i64().unwrap()).unwrap();
        unsafe { libc::kill(pid, libc::SIGKILL) };
        host.real_input.close().await;
        host.kill_sync();
        let _ = std::fs::remove_dir_all(&state);
    }

    /// The driver as its makers publish it types into Notepad without the focus.
    /// `.github/workflows/cua-native-check.yml` runs it.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    #[ignore = "needs the published driver and a desktop"]
    async fn live_windows_driver_types_in_the_background() {
        let state = std::env::temp_dir().join(format!("sc-win-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&state).unwrap();
        let mut paths = SaintPaths::resolve();
        paths.state_dir = state.clone();
        paths.agent_cursor_preference_path = state.join("cursor.json");
        let host = Arc::new(CuaDriverHost::new(paths));
        let opened = ask(&host, call("launch_app", json!({ "name": "notepad" }))).await;
        assert_eq!(opened["ok"], true, "{opened}");
        let mut window = Value::Null;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let list = ask(&host, call("list_windows", json!({}))).await;
            let rows = list["result"]["structuredContent"]["windows"]
                .as_array()
                .cloned();
            let is_notepad = |row: &Value| {
                let title = row["title"].as_str().unwrap_or_default();
                title.ends_with("Notepad")
            };
            if let Some(row) = rows.unwrap_or_default().into_iter().find(is_notepad) {
                window = row;
                break;
            }
        }
        assert!(!window.is_null(), "Notepad shows a window");
        let target = json!({ "pid": window["pid"], "window_id": window["window_id"] });
        let read = || async {
            let reply = ask(&host, call("get_window_state", target.clone())).await;
            let rows = reply["result"]["structuredContent"]["elements"]
                .as_array()
                .cloned();
            let mut rows = rows.unwrap_or_else(|| panic!("{reply}")).into_iter();
            let is_text = |row: &Value| matches!(row["role"].as_str(), Some("Edit" | "Document"));
            rows.find(is_text).expect("Notepad has a text field")
        };
        let field = read().await;
        eprintln!("field: {field}");
        // As computer_help says: the text is lost until a click put the cursor into the field.
        let mut press = target.clone();
        press["element_token"] = field["element_token"].clone();
        press["delivery_mode"] = json!("background");
        let pressed = ask(&host, call("click", press)).await;
        assert_eq!(pressed["ok"], true, "{pressed}");
        assert_ne!(pressed["result"]["isError"], true, "{pressed}");
        tokio::time::sleep(Duration::from_millis(400)).await;
        let mut words = target.clone();
        words["text"] = json!("hello from Saint");
        words["delivery_mode"] = json!("background");
        let typed = ask(&host, call("type_text", words.clone())).await;
        eprintln!("typed: {typed}");
        assert_eq!(typed["ok"], true, "{typed}");
        assert_ne!(typed["result"]["isError"], true, "{typed}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let after = read().await.to_string();
        assert!(after.contains("hello from Saint"), "{after}");

        // What Escape does: the next action waits for a fresh look.
        host.emergency_stop();
        let refused = ask(&host, call("type_text", words)).await;
        assert_eq!(code(&refused), Some("computer_input_paused"), "{refused}");
        let pid = window["pid"].to_string();
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid])
            .status();
        host.kill_sync();
        let _ = std::fs::remove_dir_all(&state);
    }

    /// A Chromium browser shows its page to accessibility only when it was started that way.

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "needs Google Chrome and a session of its own; run scripts/test-linux-access.sh"]
    async fn live_chrome_opened_from_the_menu_shows_its_controls() {
        let state = PathBuf::from("/tmp").join(format!(
            "sc-chrome-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&state).unwrap();
        let mut paths = SaintPaths::resolve();
        paths.state_dir = state.clone();
        paths.agent_cursor_preference_path = state.join("cursor.json");
        let host = Arc::new(CuaDriverHost::new(paths));
        let opened = ask(&host, call("launch_app", json!({ "app": "Google Chrome" }))).await;
        assert_ne!(opened["result"]["isError"], true, "{opened}");
        let (mut pid, mut controls) = (0, Vec::new());
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_millis(400)).await;
            let list = ask(&host, call("list_windows", json!({}))).await;
            let rows = &list["result"]["structuredContent"]["windows"];
            eprintln!("{rows}");
            let is_chrome = |row: &&Value| {
                let name = row["app_name"].as_str().unwrap_or_default();
                name.to_lowercase().contains("chrome")
            };
            let mut rows = rows.as_array().into_iter().flatten();
            let Some(window) = rows.find(is_chrome) else {
                continue;
            };
            pid = i32::try_from(window["pid"].as_i64().unwrap()).unwrap();
            let read = json!({
                "pid": window["pid"], "window_id": window["window_id"], "include_screenshot": false,
            });
            let read = ask(&host, call("get_window_state", read)).await;
            let rows = read["result"]["structuredContent"]["elements"]
                .as_array()
                .cloned();
            controls = rows.unwrap_or_default();
            controls.retain(|row| row["ref"].is_string());
            if !controls.is_empty() {
                break;
            }
        }
        eprintln!("{} controls: {}", controls.len(), json!(controls));
        if pid > 0 {
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        host.kill_sync();
        let _ = std::fs::remove_dir_all(&state);
        assert!(!controls.is_empty());
    }

    #[tokio::test]
    async fn streams_binary_preview_frames_over_tauri_channel_and_clears_on_unsubscribe() {
        let host = Arc::new(CuaDriverHost::new(SaintPaths::resolve()));
        let captured = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let captured_tx = Arc::clone(&captured);

        let channel = tauri::ipc::Channel::new(move |body| {
            if let tauri::ipc::InvokeResponseBody::Raw(bytes) = body {
                captured_tx.lock().unwrap().push(bytes);
            }
            Ok(())
        });

        host.subscribe_preview(Some(channel));
        let jpeg_a = vec![0xFFu8, 0xD8, 0xAA, 0xBB, 0xFF, 0xD9];
        let jpeg_b = vec![0xFFu8, 0xD8, 0x01, 0x02, 0xFF, 0xD9];
        host.emit_preview_frame(0x0000_0001_0000_002A, jpeg_a.clone());
        host.emit_preview_frame(42, jpeg_b.clone());

        host.unsubscribe_preview();
        assert!(host.preview_channel.lock().unwrap().is_none());
        host.emit_preview_frame(42, vec![0xFF, 0xD8, 0xFF, 0xD9]);

        let frames = captured.lock().unwrap();
        assert_eq!(frames.len(), 2);

        let first = &frames[0];
        assert_eq!(
            first.len(),
            COMPUTER_PREVIEW_BINARY_HEADER_BYTES + jpeg_a.len()
        );
        assert_eq!(
            u64::from_le_bytes(first[0..8].try_into().unwrap()),
            0x0000_0001_0000_002A
        );
        assert_eq!(u64::from_le_bytes(first[8..16].try_into().unwrap()), 1);
        assert_eq!(&first[16..], jpeg_a.as_slice());

        let second = &frames[1];
        assert_eq!(u64::from_le_bytes(second[0..8].try_into().unwrap()), 42);
        assert_eq!(u64::from_le_bytes(second[8..16].try_into().unwrap()), 2);
        assert_eq!(&second[16..], jpeg_b.as_slice());
    }
}
