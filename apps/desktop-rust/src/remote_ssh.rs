// FILE: remote_ssh.rs
// Purpose: Manages Remote SSH hosts, `~/.ssh/config` host discovery, the remote Saint server
//          install/start/stop (scripts in `remote_ssh_scripts.rs`) and SSH tunnels
//          (Option 3.3-A).
// Layer: Desktop Remote SSH subsystem.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::remote_ssh_askpass::{
    AskpassSession, SshPassphraseCoordinator, is_ssh_auth_or_passphrase_failure,
};
pub use crate::remote_ssh_askpass::{
    DesktopRemoteSshPassphrasePrompt, DesktopRemoteSshPassphraseSubmission,
};
use crate::remote_ssh_scripts as scripts;
use crate::state::SaintPaths;

pub const DEFAULT_REMOTE_ROOT: &str = ".saint-remote";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopRemoteSshSavedHost {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_connect: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<String>,
    /// Populated dynamically in `get_state()` from `SshPassphraseCoordinator`; never persisted in saved_hosts.json.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_saved_passphrase: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopRemoteSshTestResult {
    pub host: String,
    pub reachable: bool,
    pub authenticated: bool,
    pub server_running: bool,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopRemoteSshUpdateHostInput {
    #[serde(default)]
    pub previous_host: Option<String>,
    pub target: DesktopRemoteSshSavedHost,
    #[serde(default)]
    pub passphrase: Option<String>,
    #[serde(default)]
    pub clear_passphrase: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopRemoteSshHostState {
    pub host: String,
    pub host_key: Option<String>,
    pub epoch: u64,
    pub remote_root: String,
    pub phase: String,
    pub message: Option<String>,
    pub local_port: Option<u16>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_reconnect_suppressed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopRemoteSshState {
    pub config_hosts: Vec<String>,
    pub saved_hosts: Vec<DesktopRemoteSshSavedHost>,
    pub hosts: Vec<DesktopRemoteSshHostState>,
    pub default_remote_root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_passphrase_prompt: Option<DesktopRemoteSshPassphrasePrompt>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopWorkspaceDownloadItem {
    pub cwd: String,
    pub path: String,
    pub file_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopWorkspaceDownloadInput {
    pub host: String,
    pub items: Vec<DesktopWorkspaceDownloadItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopWorkspaceSavedFile {
    pub file_name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopWorkspaceFailedFile {
    pub file_name: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopWorkspaceDownloadResult {
    pub canceled: bool,
    pub saved: Vec<DesktopWorkspaceSavedFile>,
    pub failures: Vec<DesktopWorkspaceFailedFile>,
}

/// Where workspace downloads go: a file chosen in a Save dialog (already confirmed to replace),
/// or a folder where a taken name gets " (1)" instead of being replaced.
pub enum DownloadDestination {
    File(PathBuf),
    Directory(PathBuf),
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedSavedHostsEnvelope {
    version: u32,
    hosts: Vec<DesktopRemoteSshSavedHost>,
}

/// Non-interactive ssh: never prompt for a password or host key inside the app.
/// 15s * 6 = 90s keepalive tolerance survives brief WAN/VPN stalls (matching WsTransport's
/// 90s open budget) while still detecting dead links promptly.
const SSH_BASE_OPTIONS: [&str; 10] = [
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=15",
    "-o",
    "TCPKeepAlive=yes",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=6",
];
/// Chats and diffs cross the tunnel as JSON, which packs to a fraction of its size. Only for the
/// shared connection: an ssh built without zlib, possible on Windows, refuses to start with it.

const TUNNEL_COMPRESSION: &str = "Compression=yes";
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const START_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const STOP_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
enum SshInput {
    Text(String),
    File(PathBuf),
}

struct SshRun {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// The remote server a host's tunnel forwards to, kept across reconnects.
struct Session {
    token: String,
    local_port: u16,
    remote_port: u16,
}

/// Waits between tries to bring a dropped tunnel back; the schedule ends in an error.
const RECONNECT_BACKOFF: [u64; 5] = [1, 2, 5, 15, 30];
/// OpenSSH `muxserver_listen` appends `.<16 random chars>` (+17 bytes) before linking the final
/// socket; macOS `sun_path` is 104 bytes (103 + NUL -> 86 max) and Linux is 108 bytes (-> 90 max).
#[cfg(target_os = "macos")]
const MAX_CONTROL_PATH_LENGTH: usize = 86;
#[cfg(not(target_os = "macos"))]
const MAX_CONTROL_PATH_LENGTH: usize = 90;
/// A private tunnel master's socket is named by a UUID's 32 hex digits; `%C` gives 40.
const PRIVATE_CONTROL_SOCKET_NAME_LENGTH: usize = 32;

const WINDOWS_RESERVED_DEVICE_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Sanitizes a downloaded file name for the local filesystem (strip path separators everywhere,
/// plus NTFS-illegal characters, trailing dots/spaces, and DOS reserved names on Windows).
pub(crate) fn sanitize_download_file_name_for_platform(name: &str, is_windows: bool) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "download".to_string();
    }
    let mut sanitized = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        let illegal_common = matches!(ch, '/' | '\\' | '\0') || ch.is_control();
        let illegal_windows = is_windows && matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*');
        if illegal_common || illegal_windows {
            sanitized.push('_');
        } else {
            sanitized.push(ch);
        }
    }
    if is_windows {
        while sanitized.ends_with(['.', ' ']) {
            sanitized.pop();
        }
        if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
            return "download".to_string();
        }
        let stem = sanitized
            .split_once('.')
            .map(|(head, _)| head)
            .unwrap_or(sanitized.as_str());
        if WINDOWS_RESERVED_DEVICE_NAMES
            .iter()
            .any(|reserved| stem.eq_ignore_ascii_case(reserved))
        {
            sanitized.insert(0, '_');
        }
    }
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "download".to_string()
    } else {
        sanitized
    }
}

fn local_posix_platform() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("linux-x64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("macos", "aarch64") => Some("darwin-arm64"),
        ("macos", "x86_64") => Some("darwin-x64"),
        _ => None,
    }
}

fn is_windows_missing_posix_shell_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("'sh' is not recognized")
        || lower.contains("the term 'sh' is not recognized")
        || lower.contains("sh : the term 'sh'")
}

fn resolve_ssh_executable() -> std::ffi::OsString {
    if let Some(explicit) = std::env::var_os("SAINT_SSH_BIN") {
        if !explicit.is_empty() {
            return explicit;
        }
    }
    #[cfg(target_os = "windows")]
    {
        let system_root = std::env::var_os("SystemRoot")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows"));
        let system_ssh = PathBuf::from(system_root)
            .join("System32")
            .join("OpenSSH")
            .join("ssh.exe");
        if system_ssh.is_file() {
            return system_ssh.into_os_string();
        }
    }
    std::ffi::OsString::from("ssh")
}

#[cfg(target_os = "macos")]
fn hydrated_macos_ssh_path() -> Option<&'static str> {
    static HYDRATED_PATH: OnceLock<Option<String>> = OnceLock::new();
    HYDRATED_PATH
        .get_or_init(|| {
            let mut entries: Vec<String> = Vec::new();
            let mut push_unique = |segment: &str| {
                let trimmed = segment.trim();
                if !trimmed.is_empty() && !entries.iter().any(|existing| existing == trimmed) {
                    entries.push(trimmed.to_string());
                }
            };
            // Probe the user's login shell so Homebrew and ~/.ssh/config ProxyCommand tools
            // (`cloudflared`, `aws`, `gcloud`, `tailscale`, `socat`, Homebrew `ssh`) are found
            // even when Saint is launched from Finder/Dock under launchd's minimal PATH.
            let shell = std::env::var("SHELL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "/bin/zsh".to_string());
            if let Ok(mut child) = Command::new(&shell)
                .args(["-lc", "printf '%s' \"$PATH\""])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            if status.success() {
                                let mut out = String::new();
                                if let Some(mut stdout) = child.stdout.take() {
                                    let _ = std::io::Read::read_to_string(&mut stdout, &mut out);
                                }
                                for seg in out.trim().split(':') {
                                    push_unique(seg);
                                }
                            }
                            break;
                        }
                        Ok(None) if Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        _ => {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                    }
                }
            }
            for fallback in ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"] {
                if Path::new(fallback).is_dir() {
                    push_unique(fallback);
                }
            }
            if let Some(home) = dirs::home_dir() {
                let local_bin = home.join(".local").join("bin");
                if local_bin.is_dir() {
                    if let Some(str_path) = local_bin.to_str() {
                        push_unique(str_path);
                    }
                }
            }
            if let Ok(inherited) = std::env::var("PATH") {
                for seg in inherited.split(':') {
                    push_unique(seg);
                }
            }
            (!entries.is_empty()).then(|| entries.join(":"))
        })
        .as_deref()
}

fn ssh_config_directive_args<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let trimmed = line.split('#').next().unwrap_or("").trim();
    if trimmed.len() <= keyword.len() {
        return None;
    }
    if !trimmed.is_char_boundary(keyword.len())
        || !trimmed[..keyword.len()].eq_ignore_ascii_case(keyword)
    {
        return None;
    }
    let rest = &trimmed[keyword.len()..];
    let first = rest.chars().next()?;
    if first == '=' {
        Some(rest[1..].trim())
    } else if first.is_whitespace() {
        let rest = rest.trim_start();
        Some(rest.strip_prefix('=').unwrap_or(rest).trim_start())
    } else {
        None
    }
}

fn split_ssh_config_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in input.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn glob_match_segment(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_idx, mut match_idx) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(star) = star_idx {
            pi = star + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn expand_ssh_include_pattern(pattern: &str, home: &Path, ssh_dir: &Path) -> Vec<PathBuf> {
    let expanded = if let Some(rest) = pattern
        .strip_prefix("~/")
        .or_else(|| pattern.strip_prefix("~\\"))
    {
        home.join(rest)
    } else {
        let p = PathBuf::from(pattern);
        if p.is_absolute() {
            p
        } else {
            ssh_dir.join(p)
        }
    };
    let Some(file_name) = expanded.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    if !file_name.contains('*') && !file_name.contains('?') {
        return if expanded.is_file() {
            vec![expanded]
        } else {
            Vec::new()
        };
    }
    let Some(parent) = expanded.parent() else {
        return Vec::new();
    };
    let Ok(read_dir) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut matched: Vec<PathBuf> = read_dir
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| glob_match_segment(file_name, name))
        })
        .collect();
    matched.sort();
    matched
}

/// A long-lived ssh process this desktop owns: a host's shared master, a private tunnel master,
/// or a plain `ssh -N -L` tunnel (Windows). Dropping it ends the process.
struct SshProcess {
    child: Child,
    /// The literal socket a master listens on, used for `ssh -F /dev/null -O` requests.
    control_path: Option<PathBuf>,
    /// A private tunnel master's socket is its alone and is removed when it ends (SIGKILL
    /// leaves the file behind). A host's shared master socket is reused by its successor, so
    /// that one is left to `remove_stale_control_socket`.
    owns_control_path: bool,
}

impl SshProcess {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl From<Child> for SshProcess {
    fn from(child: Child) -> Self {
        Self {
            child,
            control_path: None,
            owns_control_path: false,
        }
    }
}

impl Drop for SshProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(socket) = self.control_path.as_deref() {
            if self.owns_control_path {
                let _ = std::fs::remove_file(socket);
            } else {
                // Clean up an orphaned ControlMaster socket after SIGKILL (e.g. app restart on
                // update) only when nothing is listening on it anymore, so another process's live
                // master is never touched.
                remove_refusing_socket(socket);
            }
        }
    }
}

/// (host, remote port) to (local port, remote target host, optional dedicated tunnel).
type PortForwards = HashMap<(String, u16), (u16, &'static str, Option<SshProcess>)>;

const REMOTE_LOOPBACK_TARGETS: [&str; 2] = ["127.0.0.1", "[::1]"];

pub struct RemoteSshManager {
    paths: SaintPaths,
    saved_hosts: Mutex<Vec<DesktopRemoteSshSavedHost>>,
    live_hosts: Mutex<Vec<DesktopRemoteSshHostState>>,
    /// Tunnels to hosts that have no shared connection (a master that could not start): a
    /// private master holding one forward, or `ssh -N -L` on Windows OpenSSH. With a master
    /// the server forward lives inside it.
    tunnels: Mutex<HashMap<String, SshProcess>>,
    /// The one SSH connection per host: an `ssh -N` ControlMaster this desktop owns, with its
    /// resolved socket path. Scripts, the server forward and Browser panel forwards all
    /// multiplex over it, so a host only ever sees one login from this desktop. Its exit means
    /// the host dropped.
    masters: Mutex<HashMap<String, SshProcess>>,
    /// (host, port) pairs already logged as a forward from the user's ssh config conflicting
    /// with Saint's own, so a reconnect loop does not repeat the same explanation.
    logged_forward_conflicts: Mutex<BTreeSet<(String, u16)>>,
    /// Remote dev-server ports forwarded for the Browser panel: (host, remote port) to the
    /// local port and its `ssh -N -L` (None when the host's master holds the forward).
    /// Closed with the host's tunnel.
    port_forwards: Mutex<PortForwards>,
    sessions: Mutex<HashMap<String, Session>>,
    /// Per-host serialization lock so connects/stops/reconnects for different hosts run
    /// concurrently while operations on the same host remain strictly serialized.
    connect_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    client_id: String,
    reconnecting: Mutex<BTreeSet<String>>,
    /// Bumped by disconnect, stop and forget: a connect or reconnect that started under an older
    /// value gives up instead of bringing the server back the user just stopped.
    generations: Mutex<HashMap<String, u64>>,
    /// Fires on every saved/live state mutation so desktop windows and LAN relay SSE clients
    /// stay in sync with intermediate connect phases, auto-connect, and background reconnects.
    state_tx: tokio::sync::broadcast::Sender<()>,
    /// Coordinates SSH_ASKPASS passphrase prompts and optional remembered passphrases.
    passphrases: Arc<SshPassphraseCoordinator>,
}

const CONNECT_CANCELLED: &str = "Connection cancelled.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectMode {
    /// Explicit user Connect / Retry: may upgrade an older protocol-incompatible server.
    UserConnect,
    /// Startup auto-connect for saved hosts: reuses compatible servers and never kills incompatible peers.
    AutoConnect,
    /// Non-destructive reconnect (sidebar, web auto-reconnect, LAN relay).
    Reconnect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnectError {
    Cancelled,
    /// Running remote server is protocol/version-incompatible; never overwrite automatically and
    /// suppress background auto-reconnect loops.
    Incompatible(String),
    Transient(String),
}

impl ConnectError {
    fn from_run_err(message: String) -> Self {
        if message == CONNECT_CANCELLED {
            Self::Cancelled
        } else {
            Self::Transient(message)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RunningServerDecision {
    Reuse {
        port: u16,
        token: String,
        version: String,
        reason: &'static str,
    },
    StartMine,
    #[allow(dead_code)]
    Refuse(String),
}

#[allow(dead_code)]
fn format_incompatible_server_message(
    host: &str,
    running_version: &str,
    my_version: &str,
    action: Option<&str>,
    detail: Option<&str>,
) -> String {
    let order = scripts::compare_install_versions(running_version, my_version);
    if order > 0 || action == Some("update-client") {
        format!(
            "{host} already runs Saint {running_version}, which is incompatible with this computer's {my_version}. Update Saint on this computer to connect, or stop the remote server first if no one else is using it."
        )
    } else if let Some(msg) = detail.map(str::trim).filter(|m| !m.is_empty()) {
        format!(
            "{host} runs Saint {running_version}, which is incompatible with this computer's {my_version} ({msg}). Click Connect to upgrade it, or stop the remote server first."
        )
    } else {
        format!(
            "{host} runs Saint {running_version}, which is incompatible with this computer's {my_version}. Click Connect to upgrade it, or stop the remote server first."
        )
    }
}

/// Decides whether to reuse or replace an already-running remote server.
///
/// Any live server that accepts this desktop's WebSocket protocol (`/ws/negotiate` 200 OK) is
/// reused untouched — whether its app version is older, equal, or newer — so desktops on
/// different versions sharing one remote account never cut active sessions. When a running
/// server is incompatible (or unreachable), this desktop starts its own compatible server
/// inside its per-client isolated home rather than blocking remote host connections.
fn is_isolated_client_root(remote_root: &str) -> bool {
    remote_root.contains("/clients/") || remote_root.starts_with("clients/")
}

fn decide_running_server_for_root(
    host: &str,
    running: Option<&scripts::ProbeServer>,
    my_version: &str,
    allow_incompatible_upgrade: bool,
    remote_root: &str,
) -> RunningServerDecision {
    if is_isolated_client_root(remote_root) {
        if let Some(server) = running {
            let order = scripts::compare_install_versions(&server.version, my_version);
            // Replacing it would end the turns and terminals that run on it. An older server that
            // speaks this protocol is kept until a later connection finds it idle.
            let keep = server.busy && server.compatible == Some(true);
            if order < 0 && !keep {
                return RunningServerDecision::StartMine;
            }
        }
    }
    decide_running_server(host, running, my_version, allow_incompatible_upgrade)
}

fn decide_running_server(
    _host: &str,
    running: Option<&scripts::ProbeServer>,
    my_version: &str,
    _allow_incompatible_upgrade: bool,
) -> RunningServerDecision {
    let Some(server) = running else {
        return RunningServerDecision::StartMine;
    };
    if server.reachable == Some(false) {
        return RunningServerDecision::StartMine;
    }
    let order = scripts::compare_install_versions(&server.version, my_version);
    match server.compatible {
        Some(true) => RunningServerDecision::Reuse {
            port: server.port,
            token: server.token.clone(),
            version: server.version.clone(),
            reason: if order == 0 {
                "same version"
            } else if order > 0 {
                "compatible newer version"
            } else {
                "compatible older version"
            },
        },
        Some(false) => RunningServerDecision::StartMine,
        None => {
            if order >= 0 {
                RunningServerDecision::Reuse {
                    port: server.port,
                    token: server.token.clone(),
                    version: server.version.clone(),
                    reason: if order == 0 {
                        "same version"
                    } else {
                        "newer version"
                    },
                }
            } else {
                RunningServerDecision::StartMine
            }
        }
    }
}

impl RemoteSshManager {
    pub fn new(paths: SaintPaths) -> Self {
        let initial_saved = Self::read_saved_hosts(&paths.remote_ssh_hosts_path);
        let (client_id, _existed) =
            Self::ensure_client_id(&paths.state_dir.join("remote-ssh-client-id"));
        let (state_tx, _) = tokio::sync::broadcast::channel(64);
        let passphrases = Arc::new(SshPassphraseCoordinator::new(&paths.state_dir));
        Self {
            paths,
            saved_hosts: Mutex::new(initial_saved),
            live_hosts: Mutex::new(Vec::new()),
            tunnels: Mutex::new(HashMap::new()),
            masters: Mutex::new(HashMap::new()),
            logged_forward_conflicts: Mutex::new(BTreeSet::new()),
            port_forwards: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            connect_locks: Mutex::new(HashMap::new()),
            client_id,
            reconnecting: Mutex::new(BTreeSet::new()),
            generations: Mutex::new(HashMap::new()),
            state_tx,
            passphrases,
        }
    }

    pub fn subscribe_state_changes(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.state_tx.subscribe()
    }

    fn connect_lock_for(&self, host: &str) -> Arc<Mutex<()>> {
        let mut guard = self
            .connect_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            guard
                .entry(host.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn cleanup_unused_connect_lock(&self, host: &str) {
        if let Ok(mut guard) = self.connect_locks.lock() {
            if guard
                .get(host)
                .is_some_and(|lock| Arc::strong_count(lock) == 1)
            {
                guard.remove(host);
            }
        }
    }

    fn notify_state_change(&self) {
        let _ = self.state_tx.send(());
    }

    fn start_askpass_session(&self, host: &str) -> Option<AskpassSession> {
        let tx = self.state_tx.clone();
        self.passphrases.start_session(
            host,
            Arc::new(move || {
                let _ = tx.send(());
            }),
        )
    }

    pub fn submit_passphrase(
        &self,
        submission: DesktopRemoteSshPassphraseSubmission,
    ) -> Result<(), String> {
        if self.passphrases.submit(submission)? {
            self.notify_state_change();
        }
        Ok(())
    }

    fn is_client_id(value: &str) -> bool {
        let Some((name, hex)) = value.rsplit_once('-') else {
            return false;
        };
        let first_ok = name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        first_ok
            && name.len() <= 41
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
            && hex.len() == 8
            && hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
    }

    /// This desktop's name on remote hosts (`<user>-<8 hex>`), shared with the Electron build's
    /// file so threads created there stay visible. One remote server partitions data by it.
    /// Returns the id and whether it was saved before this run.
    fn ensure_client_id(path: &Path) -> (String, bool) {
        if let Ok(saved) = std::fs::read_to_string(path) {
            if Self::is_client_id(saved.trim()) {
                return (saved.trim().to_string(), true);
            }
        }
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_default()
            .to_lowercase();
        let mut name = String::new();
        for c in user.chars() {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' {
                name.push(c);
            } else if !name.ends_with('-') {
                name.push('-');
            }
        }
        let name: String = name
            .trim_start_matches(['-', '_'])
            .trim_end_matches('-')
            .chars()
            .take(32)
            .collect();
        let name = if name.is_empty() {
            "user".to_string()
        } else {
            name
        };
        let id = format!("{name}-{}", &Uuid::new_v4().simple().to_string()[..8]);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, &id);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        (id, false)
    }

    pub fn is_valid_ssh_user(value: &str) -> bool {
        let trimmed = value.trim();
        !trimmed.is_empty()
            && trimmed.len() <= 64
            && !trimmed.starts_with('-')
            && trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    }

    pub fn is_valid_ssh_target(value: &str) -> bool {
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed.len() > 253 || trimmed.starts_with('-') {
            return false;
        }
        let host_part = if let Some((user_part, rest_host)) = trimmed.split_once('@') {
            if !Self::is_valid_ssh_user(user_part) || rest_host.contains('@') {
                return false;
            }
            rest_host
        } else {
            trimmed
        };
        if host_part.is_empty() || host_part.starts_with('-') {
            return false;
        }
        if host_part.starts_with('[') && host_part.ends_with(']') {
            let inner = &host_part[1..host_part.len() - 1];
            return !inner.is_empty()
                && inner
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.');
        }
        let mut chars = host_part.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        if !(first.is_ascii_alphanumeric() || first == '_') {
            return false;
        }
        chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '%' | ':' | '-'))
    }

    pub fn normalize_remote_root(value: &str) -> Option<String> {
        let trimmed = value.trim().trim_start_matches("~/").trim_end_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        if !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'))
        {
            return None;
        }
        for segment in trimmed.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return None;
            }
        }
        Some(trimmed.to_string())
    }

    pub fn remote_root_process_pattern(remote_root: &str) -> String {
        let mut chars = remote_root.chars();
        match chars.next() {
            Some(first) => format!("[{first}]{}", chars.as_str()),
            None => String::new(),
        }
    }

    fn generate_host_key() -> String {
        Uuid::new_v4().simple().to_string()[..8].to_string()
    }

    fn read_saved_hosts(path: &Path) -> Vec<DesktopRemoteSshSavedHost> {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        if let Ok(envelope) = serde_json::from_str::<PersistedSavedHostsEnvelope>(&raw) {
            return envelope.hosts;
        }
        serde_json::from_str::<Vec<DesktopRemoteSshSavedHost>>(&raw).unwrap_or_default()
    }

    fn persist_saved_hosts(&self, hosts: &[DesktopRemoteSshSavedHost]) {
        let envelope = PersistedSavedHostsEnvelope {
            version: 1,
            hosts: hosts.to_vec(),
        };
        if let Ok(serialized) = serde_json::to_string_pretty(&envelope) {
            // In one step: a crash halfway through would lose every saved host.
            let path = &self.paths.remote_ssh_hosts_path;
            let draft = path.with_extension("json.tmp");
            let saved = std::fs::write(&draft, format!("{serialized}\n"))
                .and_then(|()| std::fs::rename(&draft, path));
            if let Err(error) = saved {
                eprintln!("[remote-ssh] Could not save the hosts: {error}");
                let _ = std::fs::remove_file(&draft);
            }
        }
    }

    #[cfg(test)]
    pub fn parse_ssh_config_hosts(raw: &str) -> Vec<String> {
        let mut hosts = BTreeSet::new();
        Self::collect_ssh_config_hosts_from_text(raw, &mut hosts);
        hosts.into_iter().collect()
    }

    fn collect_ssh_config_hosts_from_text(raw: &str, hosts: &mut BTreeSet<String>) {
        for line in raw.lines() {
            if let Some(rest) = ssh_config_directive_args(line, "host") {
                for alias in split_ssh_config_tokens(rest) {
                    if !alias.contains('*')
                        && !alias.contains('?')
                        && !alias.starts_with('!')
                        && Self::is_valid_ssh_target(&alias)
                    {
                        hosts.insert(alias);
                    }
                }
            }
        }
    }

    fn collect_ssh_config_hosts_from_file(
        path: &Path,
        home: &Path,
        ssh_dir: &Path,
        depth: usize,
        visited: &mut BTreeSet<PathBuf>,
        hosts: &mut BTreeSet<String>,
    ) {
        if depth > 8 {
            return;
        }
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if !visited.insert(canonical) {
            return;
        }
        let Ok(raw) = std::fs::read_to_string(path) else {
            return;
        };
        Self::collect_ssh_config_hosts_from_text(&raw, hosts);
        for line in raw.lines() {
            if let Some(rest) = ssh_config_directive_args(line, "include") {
                for pattern in split_ssh_config_tokens(rest) {
                    for included in expand_ssh_include_pattern(&pattern, home, ssh_dir) {
                        Self::collect_ssh_config_hosts_from_file(
                            &included,
                            home,
                            ssh_dir,
                            depth + 1,
                            visited,
                            hosts,
                        );
                    }
                }
            }
        }
    }

    fn discover_ssh_config_hosts() -> Vec<String> {
        let Some(home) = dirs::home_dir() else {
            return Vec::new();
        };
        let ssh_dir = home.join(".ssh");
        let config_path = ssh_dir.join("config");
        let mut hosts = BTreeSet::new();
        let mut visited = BTreeSet::new();
        Self::collect_ssh_config_hosts_from_file(
            &config_path,
            &home,
            &ssh_dir,
            0,
            &mut visited,
            &mut hosts,
        );
        hosts.into_iter().collect()
    }

    /// Ends an ssh process and reaps it; a private tunnel master's socket goes with it.
    fn kill_and_reap(process: impl Into<SshProcess>) {
        drop(process.into());
    }

    /// Drops exited tunnels; a connected host whose tunnel exited turns `reconnecting`. Returns
    /// every `reconnecting` host nothing brings back yet, for the monitor: most callers only want
    /// the state and ignore the answer, so a host must not depend on who noticed its loss.
    fn reconcile_tunnels(&self) -> Vec<String> {
        let mut dead_hosts: Vec<(String, String)> = Vec::new();
        if let Ok(mut tunnels) = self.tunnels.lock() {
            tunnels.retain(|host, child| match child.try_wait() {
                Ok(Some(status)) => {
                    let reason = status
                        .code()
                        .map_or_else(|| "signal".to_string(), |c| format!("exit {c}"));
                    dead_hosts.push((host.clone(), reason));
                    false
                }
                Err(err) => {
                    dead_hosts.push((host.clone(), format!("wait error: {err}")));
                    false
                }
                Ok(None) => true,
            });
        }
        if let Ok(mut masters) = self.masters.lock() {
            masters.retain(|host, child| {
                let reason = match child.try_wait() {
                    Ok(None) => return true,
                    Ok(Some(status)) => status
                        .code()
                        .map_or_else(|| "signal".to_string(), |c| format!("exit {c}")),
                    Err(err) => format!("wait error: {err}"),
                };
                if !dead_hosts.iter().any(|(h, _)| h == host) {
                    dead_hosts.push((host.clone(), format!("shared connection {reason}")));
                }
                false
            });
        }
        let mut transitioned = false;
        let mut reconnect_hosts = Vec::new();
        if let Ok(mut live) = self.live_hosts.lock() {
            for entry in live.iter_mut() {
                let dead = dead_hosts.iter().find(|(host, _)| host == &entry.host);
                if let (Some((_, reason)), "connected") = (dead, entry.phase.as_str()) {
                    eprintln!(
                        "[remote-ssh] {} tunnel closed ({reason}), reconnecting",
                        entry.host
                    );
                    entry.phase = "reconnecting".to_string();
                    entry.local_port = None;
                    entry.message = None;
                    transitioned = true;
                }
                if entry.phase == "reconnecting" {
                    reconnect_hosts.push(entry.host.clone());
                }
            }
        }
        if let Ok(active) = self.reconnecting.lock() {
            reconnect_hosts.retain(|host| !active.contains(host));
        }
        if transitioned {
            self.notify_state_change();
        }
        reconnect_hosts
    }

    pub fn get_state(&self) -> DesktopRemoteSshState {
        self.reconcile_tunnels();
        let saved: Vec<DesktopRemoteSshSavedHost> = self
            .saved_hosts
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
            .into_iter()
            .map(|mut h| {
                h.has_saved_passphrase = if self.passphrases.has_remembered_passphrase(&h.host) {
                    Some(true)
                } else {
                    None
                };
                h
            })
            .collect();
        let hosts = self
            .live_hosts
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        DesktopRemoteSshState {
            config_hosts: Self::discover_ssh_config_hosts(),
            saved_hosts: saved,
            hosts,
            default_remote_root: self.default_client_remote_root(),
            pending_passphrase_prompt: self.passphrases.pending_prompt(),
        }
    }

    fn reserve_local_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .unwrap_or(42890)
    }

    fn local_port_available(port: u16) -> bool {
        port > 0 && TcpListener::bind(("127.0.0.1", port)).is_ok()
    }

    fn sanitize_optional_field(raw: Option<&str>) -> Option<String> {
        let trimmed = raw?.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || trimmed.chars().any(|c| c == '\0' || c == '\n' || c == '\r')
        {
            return None;
        }
        Some(trimmed.to_string())
    }

    fn sanitize_ssh_user(raw: Option<&str>) -> Option<String> {
        let trimmed = raw?.trim();
        if !Self::is_valid_ssh_user(trimmed) {
            return None;
        }
        Some(trimmed.to_string())
    }

    pub fn ssh_connection_option_args(entry: &DesktopRemoteSshSavedHost) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(port) = entry.port.filter(|p| *p > 0) {
            args.push("-p".to_string());
            args.push(port.to_string());
        }
        if let Some(user) = Self::sanitize_ssh_user(entry.user.as_deref()) {
            if !entry.host.contains('@') {
                args.push("-l".to_string());
                args.push(user);
            }
        }
        if let Some(identity_file) = Self::sanitize_optional_field(entry.identity_file.as_deref()) {
            args.push("-i".to_string());
            args.push(identity_file);
        }
        args
    }

    pub fn parse_test_host_output(
        host: &str,
        exit_success: bool,
        stdout: &str,
        stderr: &str,
    ) -> DesktopRemoteSshTestResult {
        if exit_success && stdout.contains("SAINT_SSH_OK") {
            let server_running = stdout.contains("SAINT_SERVER_RUNNING");
            let message = if server_running {
                "SSH reachable · authenticated · Saint server is running.".to_string()
            } else {
                "SSH reachable · authenticated · Saint server is stopped.".to_string()
            };
            return DesktopRemoteSshTestResult {
                host: host.to_string(),
                reachable: true,
                authenticated: true,
                server_running,
                message,
            };
        }
        let detail = stderr.trim();
        let lower = detail.to_ascii_lowercase();
        if is_windows_missing_posix_shell_stderr(detail) {
            return DesktopRemoteSshTestResult {
                host: host.to_string(),
                reachable: true,
                authenticated: true,
                server_running: false,
                message: "Connected to a Windows SSH host without a POSIX shell. Remote SSH hosts currently require Linux, macOS, or WSL.".to_string(),
            };
        }
        let auth_failure = lower.contains("permission denied")
            || lower.contains("publickey")
            || lower.contains("authentication failed");
        let message = if detail.is_empty() {
            format!("Could not reach {host} over SSH.")
        } else {
            detail.lines().last().unwrap_or(detail).to_string()
        };
        DesktopRemoteSshTestResult {
            host: host.to_string(),
            reachable: auth_failure,
            authenticated: false,
            server_running: false,
            message,
        }
    }

    fn upsert_saved_entry(
        &self,
        previous_host: Option<&str>,
        input: DesktopRemoteSshSavedHost,
        promote_to_front: bool,
    ) -> Result<DesktopRemoteSshSavedHost, String> {
        let host = input.host.trim().to_string();
        if !Self::is_valid_ssh_target(&host) {
            return Err("Enter an SSH host such as `devbox` or `user@example.com`.".to_string());
        }
        let normalized_root = match input.remote_root.as_deref() {
            None | Some("") => None,
            Some(raw) => Some(Self::normalize_remote_root(raw).ok_or_else(|| {
                "The remote folder must be a relative path inside the home folder.".to_string()
            })?),
        };
        let prev = previous_host
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&host);

        let mut saved_guard = self.saved_hosts.lock().map_err(|e| e.to_string())?;
        let existing = saved_guard
            .iter()
            .find(|h| h.host == prev || h.host == host)
            .cloned();
        let existing_key = input
            .host_key
            .clone()
            .or_else(|| existing.as_ref().and_then(|h| h.host_key.clone()))
            .unwrap_or_else(Self::generate_host_key);

        let entry = DesktopRemoteSshSavedHost {
            host: host.clone(),
            remote_root: normalized_root,
            host_key: Some(existing_key),
            auto_connect: if promote_to_front {
                None
            } else {
                input
                    .auto_connect
                    .or_else(|| existing.as_ref().and_then(|h| h.auto_connect))
            },
            label: Self::sanitize_optional_field(input.label.as_deref())
                .or_else(|| existing.as_ref().and_then(|h| h.label.clone())),
            user: Self::sanitize_ssh_user(input.user.as_deref())
                .or_else(|| existing.as_ref().and_then(|h| h.user.clone())),
            port: input
                .port
                .filter(|p| *p > 0)
                .or_else(|| existing.as_ref().and_then(|h| h.port)),
            identity_file: Self::sanitize_optional_field(input.identity_file.as_deref())
                .or_else(|| existing.as_ref().and_then(|h| h.identity_file.clone())),
            has_saved_passphrase: None,
        };

        if promote_to_front {
            saved_guard.retain(|h| h.host != prev && h.host != host);
            saved_guard.insert(0, entry.clone());
        } else if let Some(pos) = saved_guard
            .iter()
            .position(|h| h.host == prev || h.host == host)
        {
            saved_guard[pos] = entry.clone();
            let mut idx = 0;
            saved_guard.retain(|h| {
                let keep = idx == pos || (h.host != prev && h.host != host);
                idx += 1;
                keep
            });
        } else {
            saved_guard.insert(0, entry.clone());
        }
        self.persist_saved_hosts(&saved_guard);
        Ok(entry)
    }

    pub fn update_host(
        &self,
        input: DesktopRemoteSshUpdateHostInput,
    ) -> Result<DesktopRemoteSshState, String> {
        let host = input.target.host.trim().to_string();
        if !Self::is_valid_ssh_target(&host) {
            return Err("Enter an SSH host such as `devbox` or `user@example.com`.".to_string());
        }
        let normalized_root = match input.target.remote_root.as_deref() {
            None | Some("") => None,
            Some(raw) => Some(Self::normalize_remote_root(raw).ok_or_else(|| {
                "The remote folder must be a relative path inside the home folder.".to_string()
            })?),
        };
        let prev = input
            .previous_host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&host);

        {
            let mut saved_guard = self.saved_hosts.lock().map_err(|e| e.to_string())?;
            let existing = saved_guard
                .iter()
                .find(|h| h.host == prev || h.host == host)
                .cloned();
            let host_key = input
                .target
                .host_key
                .clone()
                .or_else(|| existing.as_ref().and_then(|h| h.host_key.clone()))
                .unwrap_or_else(Self::generate_host_key);

            let entry = DesktopRemoteSshSavedHost {
                host: host.clone(),
                remote_root: normalized_root.clone(),
                host_key: Some(host_key),
                auto_connect: input
                    .target
                    .auto_connect
                    .or_else(|| existing.as_ref().and_then(|h| h.auto_connect)),
                label: Self::sanitize_optional_field(input.target.label.as_deref()),
                user: Self::sanitize_ssh_user(input.target.user.as_deref()),
                port: input.target.port.filter(|p| *p > 0),
                identity_file: Self::sanitize_optional_field(input.target.identity_file.as_deref()),
                has_saved_passphrase: None,
            };

            if let Some(pos) = saved_guard
                .iter()
                .position(|h| h.host == prev || h.host == host)
            {
                saved_guard[pos] = entry;
                let mut idx = 0;
                saved_guard.retain(|h| {
                    let keep = idx == pos || (h.host != prev && h.host != host);
                    idx += 1;
                    keep
                });
            } else {
                saved_guard.insert(0, entry);
            }
            self.persist_saved_hosts(&saved_guard);
        }

        if prev != host {
            // Like disconnect: bump before closing, so a connect or port forward still running
            // under the old name gives up instead of recording itself under a name now gone.
            self.cancel_connects(prev);
            self.close_port_forwards(Some(prev));
            let replaced = self.tunnels.lock().ok().and_then(|mut tunnels| {
                let child = tunnels.remove(prev)?;
                tunnels.insert(host.clone(), child)
            });
            drop(replaced);
            let replaced_master = self.masters.lock().ok().and_then(|mut masters| {
                let child = masters.remove(prev)?;
                masters.insert(host.clone(), child)
            });
            drop(replaced_master);
            if let Ok(mut sessions) = self.sessions.lock() {
                if let Some(session) = sessions.remove(prev) {
                    sessions.insert(host.clone(), session);
                }
            }
            if let Ok(mut live_guard) = self.live_hosts.lock() {
                if let Some(live) = live_guard.iter_mut().find(|h| h.host == prev) {
                    live.host = host.clone();
                    if let Some(root) = normalized_root {
                        live.remote_root = root;
                    }
                }
            }
            self.cleanup_unused_connect_lock(prev);
            cleanup_unused_control_master_lock(prev);
            self.passphrases.rename_host(prev, &host);
        }

        if input.clear_passphrase {
            self.passphrases.cancel_for_host(&host);
            self.passphrases.clear_passphrase(&host);
        } else if let Some(passphrase) = input.passphrase {
            if !passphrase.is_empty() {
                self.passphrases.cancel_for_host(&host);
                self.passphrases.store_passphrase(&host, passphrase, true);
            }
        }

        self.notify_state_change();
        Ok(self.get_state())
    }

    pub fn test_host_probe_command(remote_root: &str) -> String {
        let pattern = Self::remote_root_process_pattern(remote_root);
        // Run inside POSIX `sh -c '...'` with no nested single quotes so remote users
        // whose login shell is fish, csh, or tcsh execute the probe cleanly.
        let inner = format!(
            "printf \"SAINT_SSH_OK\\n\"; if pgrep -f \"{pattern}\" >/dev/null 2>&1; then printf \"SAINT_SERVER_RUNNING\\n\"; else printf \"SAINT_SERVER_STOPPED\\n\"; fi"
        );
        format!("sh -c {}", scripts::quote_shell(&inner))
    }

    pub fn test_host(
        &self,
        input: DesktopRemoteSshSavedHost,
    ) -> Result<DesktopRemoteSshTestResult, String> {
        let host = input.host.trim().to_string();
        if !Self::is_valid_ssh_target(&host) {
            return Err("Enter an SSH host such as `devbox` or `user@example.com`.".to_string());
        }
        let remote_root = input
            .remote_root
            .as_deref()
            .and_then(Self::normalize_remote_root)
            .unwrap_or_else(|| self.default_client_remote_root());
        let saved_entry = self
            .saved_hosts
            .lock()
            .ok()
            .and_then(|g| g.iter().find(|h| h.host == host).cloned());
        let merged = DesktopRemoteSshSavedHost {
            host: host.clone(),
            remote_root: Some(remote_root.clone()),
            host_key: input.host_key,
            auto_connect: input.auto_connect,
            label: input.label,
            user: input
                .user
                .or_else(|| saved_entry.as_ref().and_then(|s| s.user.clone())),
            port: input
                .port
                .or_else(|| saved_entry.as_ref().and_then(|s| s.port)),
            identity_file: input
                .identity_file
                .or_else(|| saved_entry.as_ref().and_then(|s| s.identity_file.clone())),
            has_saved_passphrase: None,
        };
        let extra_args = Self::ssh_connection_option_args(&merged);
        let probe_cmd = Self::test_host_probe_command(&remote_root);
        let askpass = self.start_askpass_session(&host);
        let mut ssh_cmd = Self::ssh_program();
        if let Some(ref session) = askpass {
            session.apply_to_command(&mut ssh_cmd);
        } else {
            ssh_cmd.args(["-o", "BatchMode=yes"]);
        }
        ssh_cmd.args([
            "-o",
            "ConnectTimeout=8",
            "-o",
            "ClearAllForwardings=yes",
        ]);
        ssh_cmd.args(&extra_args);
        ssh_cmd.arg("--").arg(&host).arg(&probe_cmd);
        ssh_cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = match ssh_cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                return Ok(DesktopRemoteSshTestResult {
                    host,
                    reachable: false,
                    authenticated: false,
                    server_running: false,
                    message: format!("Failed to invoke ssh: {err}"),
                });
            }
        };
        let read_pipe = |pipe: Option<Box<dyn std::io::Read + Send>>| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut p) = pipe {
                    let _ = p.read_to_end(&mut buf);
                }
                String::from_utf8_lossy(&buf).into_owned()
            })
        };
        let stdout_thread = read_pipe(
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
        );
        let stderr_thread = read_pipe(
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
        );
        let mut deadline = Instant::now() + Duration::from_secs(15);
        let status = loop {
            if self.passphrases.has_pending_prompt_for(&host) {
                deadline = Instant::now() + Duration::from_secs(15);
            }
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                _ => {
                    Self::kill_and_reap(child);
                    break None;
                }
            }
        };
        let stdout = stdout_thread.join().unwrap_or_default();
        let stderr = stderr_thread.join().unwrap_or_default();
        let Some(status) = status else {
            return Ok(DesktopRemoteSshTestResult {
                host,
                reachable: false,
                authenticated: false,
                server_running: false,
                message: "Timed out while testing SSH connection.".to_string(),
            });
        };
        if !status.success()
            && askpass
                .as_ref()
                .is_some_and(AskpassSession::used_cached_without_prompt)
            && is_ssh_auth_or_passphrase_failure(&stderr)
        {
            self.passphrases.clear_passphrase(&host);
        }
        Ok(Self::parse_test_host_output(
            &host,
            status.success(),
            &stdout,
            &stderr,
        ))
    }

    /// Installs this build's server on the host when needed, starts it (or reuses any live
    /// protocol-compatible server), then forwards a local loopback port to it. Connects run one
    /// at a time, so a second caller waits and then finds the host connected.
    pub fn connect(
        &self,
        input: DesktopRemoteSshSavedHost,
    ) -> Result<DesktopRemoteSshHostState, String> {
        self.connect_inner(input, ConnectMode::UserConnect)
    }

    /// Re-establishes a host's tunnel in place without marking `auto_connect = false`, flashing
    /// `idle`, or setting `auto_reconnect_suppressed`. Reuses any compatible running remote server.
    pub fn reconnect(
        &self,
        input: DesktopRemoteSshSavedHost,
    ) -> Result<DesktopRemoteSshHostState, String> {
        self.connect_inner(input, ConnectMode::Reconnect)
    }

    fn auto_connect(
        &self,
        input: DesktopRemoteSshSavedHost,
    ) -> Result<DesktopRemoteSshHostState, String> {
        self.connect_inner(input, ConnectMode::AutoConnect)
    }

    fn connect_inner(
        &self,
        input: DesktopRemoteSshSavedHost,
        mode: ConnectMode,
    ) -> Result<DesktopRemoteSshHostState, String> {
        let user_connect = matches!(mode, ConnectMode::UserConnect);
        let auto_connect = matches!(mode, ConnectMode::AutoConnect);
        let force_reconnect = matches!(mode, ConnectMode::Reconnect);
        // Matches `decide_running_server`: compatible live servers are always reused, while an
        // incompatible running server (e.g. after an app update) is replaced inside this client's
        // isolated home rather than failing with `Incompatible` on startup auto-connect.
        let allow_incompatible_upgrade = true;
        let trimmed_host = input.host.trim().to_string();
        let generation = self.generation(&trimmed_host);
        let host_lock = self.connect_lock_for(&trimmed_host);
        let _serial = host_lock.lock().map_err(|e| e.to_string())?;
        // Stopped or disconnected while this connect waited for the previous one: abort BEFORE
        // persisting `auto_connect: true` via `upsert_saved_entry`.
        if self.generation(&trimmed_host) != generation {
            return self
                .host_state(&trimmed_host)
                .ok_or_else(|| CONNECT_CANCELLED.to_string());
        }
        let entry = self.upsert_saved_entry(None, input, user_connect)?;
        let host = entry.host.clone();
        let host_key = entry
            .host_key
            .clone()
            .unwrap_or_else(Self::generate_host_key);
        if self.generation(&host) != generation {
            return self
                .host_state(&host)
                .ok_or_else(|| CONNECT_CANCELLED.to_string());
        }
        let remote_root = match entry.remote_root.clone() {
            Some(root) => root,
            None => match self.resolve_default_root(&entry) {
                Ok(root) => root,
                Err(message) => {
                    let root = self.default_client_remote_root();
                    return Ok(self.set_phase(&host, &host_key, &root, "error", Some(message)));
                }
            },
        };

        // The tunnel outlives a server that exited after idling; reconnect when it no longer answers.
        self.reconcile_tunnels();
        let live_port = self
            .sessions
            .lock()
            .ok()
            .and_then(|s| s.get(&host).map(|s| s.local_port));
        let connected = self.live_hosts.lock().ok().is_some_and(|live| {
            live.iter()
                .any(|h| h.host == host && h.phase == "connected" && h.remote_root == remote_root)
        });
        if !force_reconnect
            && connected
            && live_port.is_some_and(|p| Self::answers_health(p, Duration::from_secs(5)))
        {
            if let Some(state) = self.host_state(&host) {
                return Ok(state);
            }
        }
        if force_reconnect && connected {
            self.set_phase(&host, &host_key, &remote_root, "reconnecting", None);
        }
        // Connect clicked by the user (or fresh startup auto-connect) always starts clean: drop
        // whatever stale connection this desktop holds to the host so ensure_control_master asks
        // any leftover master on the shared socket to exit and starts a fresh one.
        if user_connect || auto_connect {
            self.drop_host_connection(&host);
        }

        let mut attempt = self.run_connect(
            &entry,
            &remote_root,
            &host_key,
            force_reconnect && connected,
            allow_incompatible_upgrade,
            generation,
        );
        if (user_connect || auto_connect) && self.generation(&host) == generation {
            if let Err(ConnectError::Transient(message)) = &attempt {
                eprintln!(
                    "[remote-ssh] {host} connect failed, retrying on a new connection: {message}"
                );
                self.drop_host_connection(&host);
                if auto_connect {
                    // Brief pause on startup auto-connect so a restarting app's torn-down
                    // ControlMaster socket or waking network stack settles before the retry.
                    let retry_until = Instant::now() + Duration::from_secs(1);
                    while Instant::now() < retry_until && self.generation(&host) == generation {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                if self.generation(&host) == generation {
                    attempt = self.run_connect(
                        &entry,
                        &remote_root,
                        &host_key,
                        false,
                        allow_incompatible_upgrade,
                        generation,
                    );
                }
            }
        }
        match attempt {
            Ok(state) => Ok(state),
            Err(error) => {
                if let Some(child) = self.tunnels.lock().ok().and_then(|mut t| t.remove(&host)) {
                    Self::kill_and_reap(child);
                }
                // A failed connect leaves no idle login behind on the host.
                self.close_master(&host);
                match error {
                    ConnectError::Cancelled => self
                        .host_state(&host)
                        .ok_or_else(|| CONNECT_CANCELLED.to_string()),
                    ConnectError::Incompatible(message) => {
                        eprintln!("[remote-ssh] {host} refused (incompatible server): {message}");
                        Ok(self.set_phase_suppressed(
                            &host,
                            &host_key,
                            &remote_root,
                            "error",
                            Some(message),
                        ))
                    }
                    ConnectError::Transient(message) => {
                        eprintln!("[remote-ssh] {host} failed: {message}");
                        Ok(self.set_phase(&host, &host_key, &remote_root, "error", Some(message)))
                    }
                }
            }
        }
    }

    fn run_connect(
        &self,
        entry: &DesktopRemoteSshSavedHost,
        remote_root: &str,
        host_key: &str,
        // A background reconnect keeps its `reconnecting` phase instead of flashing the steps.
        quiet: bool,
        // Allow upgrading an older *incompatible* running server (never downgrades newer servers,
        // and never replaces a protocol-compatible live server).
        allow_incompatible_upgrade: bool,
        generation: u64,
    ) -> Result<DesktopRemoteSshHostState, ConnectError> {
        let host = entry.host.as_str();
        let identity = self.install_identity().map_err(ConnectError::Transient)?;
        let target = scripts::Target {
            remote_root,
            store_root: DEFAULT_REMOTE_ROOT,
            identity: &identity,
        };
        let started_at = Instant::now();
        let step = |phase: &str| -> Result<(), ConnectError> {
            if self.generation(host) != generation {
                return Err(ConnectError::Cancelled);
            }
            eprintln!(
                "[remote-ssh] {host} {phase} +{}ms",
                started_at.elapsed().as_millis()
            );
            if !quiet {
                self.set_phase(host, host_key, remote_root, phase, None);
            }
            Ok(())
        };
        if let Some(child) = self.tunnels.lock().ok().and_then(|mut t| t.remove(host)) {
            Self::kill_and_reap(child);
        }
        // A live master keeps the host's one connection across reconnects; only the previous
        // server forward is dropped, so its local port is free to forward again.
        let previous_forward = self
            .sessions
            .lock()
            .ok()
            .and_then(|s| s.get(host).map(|s| (s.local_port, s.remote_port)));
        if let Some((local, remote)) = previous_forward {
            self.cancel_master_forward(entry, local, remote);
        }

        step("checking")?;
        self.ensure_control_master(entry);
        let probe_script = scripts::probe_script(&target).map_err(ConnectError::Transient)?;
        let probe_run = self
            .run_script(entry, &probe_script, PROBE_TIMEOUT)
            .map_err(ConnectError::from_run_err)?;
        let probe = scripts::parse_probe(&probe_run.stdout)
            .ok_or_else(|| ConnectError::Transient(Self::failure_message("reach the host", &probe_run)))?;
        if identity.runtime.as_deref() != Some("rust")
            && !scripts::is_node_supported(probe.node_version.as_deref())
        {
            return Err(ConnectError::Transient(format!(
                "{} is required on {host} {}",
                scripts::NODE_REQUIREMENT,
                probe
                    .node_version
                    .as_deref()
                    .map_or("(node was not found).".to_string(), |v| format!(
                        "(found {v})."
                    )),
            )));
        }

        let (remote_port, token) = match decide_running_server_for_root(
            host,
            probe.server.as_ref(),
            &identity.version,
            allow_incompatible_upgrade,
            &remote_root,
        ) {
            RunningServerDecision::Reuse {
                port,
                token,
                version,
                reason,
            } => {
                if version != identity.version {
                    eprintln!(
                        "[remote-ssh] {host} reusing the running Saint {version} ({reason}; this build is {})",
                        identity.version
                    );
                }
                (port, token)
            }
            RunningServerDecision::Refuse(message) => {
                return Err(ConnectError::Incompatible(message));
            }
            RunningServerDecision::StartMine => {
                if !probe.installed {
                    if !probe.tar {
                        return Err(ConnectError::Transient(format!(
                            "tar is required on {host} to install Saint."
                        )));
                    }
                    let dir = self.install_dir().map_err(ConnectError::Transient)?;
                    if identity.runtime.as_deref() == Some("rust") {
                        let remote_platform = probe.platform.as_deref().unwrap_or("");
                        let staged_target = identity
                            .targets
                            .get(remote_platform)
                            .map(|asset| (dir.join(&asset.file), asset.sha256.as_str()));
                        let local_bundle = match staged_target {
                            Some((ref path, _)) if path.is_file() => Some(path.clone()),
                            _ if Some(remote_platform) == local_posix_platform()
                                && dir.join("bundle.tar.gz").is_file() =>
                            {
                                Some(dir.join("bundle.tar.gz"))
                            }
                            _ => None,
                        };
                        if let Some(bundle_path) = local_bundle {
                            step("uploading")?;
                            let upload = self
                                .run_ssh(
                                    entry,
                                    &scripts::upload_command(&target),
                                    SshInput::File(bundle_path),
                                    UPLOAD_TIMEOUT,
                                )
                                .map_err(ConnectError::from_run_err)?;
                            if upload.code != Some(0) {
                                return Err(ConnectError::Transient(Self::failure_message(
                                    "upload the server",
                                    &upload,
                                )));
                            }
                        } else if !remote_platform.is_empty() && identity.release_base_url.is_some()
                        {
                            step("uploading")?;
                            let expected_bin_sha = identity
                                .targets
                                .get(remote_platform)
                                .and_then(|asset| asset.bin_sha256.as_deref());
                            let download_script = scripts::download_bundle_script(
                                &target,
                                remote_platform,
                                expected_bin_sha,
                            )
                            .map_err(ConnectError::Transient)?;
                            let download = self
                                .run_script(entry, &download_script, UPLOAD_TIMEOUT)
                                .map_err(ConnectError::from_run_err)?;
                            if !scripts::has_report(&download.stdout, "downloaded") {
                                return Err(ConnectError::Transient(Self::failure_message(
                                    "download the server",
                                    &download,
                                )));
                            }
                        } else {
                            return Err(ConnectError::Transient(format!(
                                "No remote-install binary for platform '{remote_platform}' and no release download URL configured."
                            )));
                        }
                    } else {
                        step("uploading")?;
                        let upload = self
                            .run_ssh(
                                entry,
                                &scripts::upload_command(&target),
                                SshInput::File(dir.join("bundle.tar.gz")),
                                UPLOAD_TIMEOUT,
                            )
                            .map_err(ConnectError::from_run_err)?;
                        if upload.code != Some(0) {
                            return Err(ConnectError::Transient(Self::failure_message(
                                "upload the server",
                                &upload,
                            )));
                        }
                        if !probe.deps_installed {
                            let deps = self
                                .run_ssh(
                                    entry,
                                    &scripts::deps_upload_command(&target),
                                    SshInput::File(dir.join("deps.tar.gz")),
                                    UPLOAD_TIMEOUT,
                                )
                                .map_err(ConnectError::from_run_err)?;
                            if deps.code != Some(0) {
                                return Err(ConnectError::Transient(Self::failure_message(
                                    "upload the dependencies",
                                    &deps,
                                )));
                            }
                        }
                    }
                    step("installing")?;
                    let install_script =
                        scripts::install_script(&target).map_err(ConnectError::Transient)?;
                    let install = self
                        .run_script(entry, &install_script, INSTALL_TIMEOUT)
                        .map_err(ConnectError::from_run_err)?;
                    if !scripts::has_report(&install.stdout, "installed") {
                        return Err(ConnectError::Transient(Self::failure_message(
                            "install the server",
                            &install,
                        )));
                    }
                }
                self.install_scanners(entry, &target, &probe);
                step("starting")?;
                let generated_token =
                    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
                let dev_url = cfg!(debug_assertions).then_some("http://localhost:5733");
                let start_script = scripts::start_script_with_policy(
                    &target,
                    &generated_token,
                    dev_url,
                    allow_incompatible_upgrade,
                )
                .map_err(ConnectError::Transient)?;
                let start = self
                    .run_script(entry, &start_script, START_TIMEOUT)
                    .map_err(ConnectError::from_run_err)?;
                match scripts::parse_start_outcome(&start.stdout) {
                    Some(scripts::StartOutcome::Started {
                        port,
                        token: existing_token,
                        version,
                        reused,
                    }) => {
                        if reused {
                            eprintln!(
                                "[remote-ssh] {host} reusing the running Saint {} started concurrently (this build is {})",
                                version.as_deref().unwrap_or("unknown"),
                                identity.version
                            );
                        }
                        (port, existing_token.unwrap_or(generated_token))
                    }
                    Some(scripts::StartOutcome::Incompatible {
                        version,
                        action,
                        message,
                    }) => {
                        return Err(ConnectError::Incompatible(
                            format_incompatible_server_message(
                                host,
                                &version,
                                &identity.version,
                                action.as_deref(),
                                message.as_deref(),
                            ),
                        ));
                    }
                    None => {
                        return Err(ConnectError::Transient(Self::failure_message(
                            "start the server",
                            &start,
                        )));
                    }
                }
            }
        };

        step("tunneling")?;
        // Keep the local port across reconnects so open windows reconnect to the same URL,
        // unless that local port is currently held by another socket (avoiding a 30s bind timeout).
        let kept_port = self
            .sessions
            .lock()
            .ok()
            .and_then(|s| s.get(host).map(|s| s.local_port))
            .filter(|&port| Self::local_port_available(port));
        let mut local_port = kept_port.unwrap_or_else(Self::reserve_local_port);
        let health = |port| Self::answers_health(port, Duration::from_secs(2));
        // Over the host's master when there is one (no second login); else its own tunnel.
        let open = |local_port| -> Result<Option<SshProcess>, ConnectError> {
            let res = if self.master_alive(host) {
                self.forward_via_master(entry, local_port, remote_port, health)
                    .map(|()| None)
            } else {
                self.open_tunnel(entry, local_port, remote_port, health)
                    .map(Some)
            };
            res.map_err(ConnectError::from_run_err)
        };
        let child = match open(local_port) {
            Ok(child) => child,
            Err(ConnectError::Cancelled) => return Err(ConnectError::Cancelled),
            Err(err) => {
                if kept_port.is_none() {
                    return Err(err);
                }
                // The kept port may have been taken between check and ssh bind; pick a fresh one.
                local_port = Self::reserve_local_port();
                open(local_port)?
            }
        };
        if self.generation(host) != generation {
            match child {
                Some(child) => Self::kill_and_reap(child),
                None => self.cancel_master_forward(entry, local_port, remote_port),
            }
            return Err(ConnectError::Cancelled);
        }
        if let Some(child) = child {
            if let Some(prev) = self
                .tunnels
                .lock()
                .ok()
                .and_then(|mut t| t.insert(host.to_string(), child))
            {
                Self::kill_and_reap(prev);
            }
        }
        let endpoint_changed = {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|e| ConnectError::Transient(e.to_string()))?;
            let changed = sessions
                .get(host)
                .map_or(true, |s| s.token != token || s.local_port != local_port);
            sessions.insert(
                host.to_string(),
                Session {
                    token,
                    local_port,
                    remote_port,
                },
            );
            changed
        };
        let state = self.set_phase_with_epoch(
            host,
            host_key,
            remote_root,
            "connected",
            None,
            endpoint_changed,
        );
        Ok(state)
    }

    fn generation(&self, host: &str) -> u64 {
        self.generations
            .lock()
            .ok()
            .and_then(|g| g.get(host).copied())
            .unwrap_or(0)
    }

    /// Makes every connect and reconnect of `host` that is running or waiting give up.
    fn cancel_connects(&self, host: &str) {
        if let Ok(mut generations) = self.generations.lock() {
            *generations.entry(host.to_string()).or_insert(0) += 1;
        }
    }

    fn host_state(&self, host: &str) -> Option<DesktopRemoteSshHostState> {
        self.live_hosts
            .lock()
            .ok()?
            .iter()
            .find(|h| h.host == host)
            .cloned()
    }

    fn set_phase(
        &self,
        host: &str,
        host_key: &str,
        remote_root: &str,
        phase: &str,
        message: Option<String>,
    ) -> DesktopRemoteSshHostState {
        self.set_phase_with_epoch(host, host_key, remote_root, phase, message, false)
    }

    /// Updates a host's phase (and optionally increments its transport epoch atomically) in a
    /// single lock acquisition so clients never observe `connected` with a stale epoch before
    /// the bump.
    fn set_phase_with_epoch(
        &self,
        host: &str,
        host_key: &str,
        remote_root: &str,
        phase: &str,
        message: Option<String>,
        increment_epoch: bool,
    ) -> DesktopRemoteSshHostState {
        let suppress = matches!(phase, "idle" | "stopping");
        self.set_phase_inner(
            host,
            host_key,
            remote_root,
            phase,
            message,
            increment_epoch,
            suppress,
        )
    }

    fn set_phase_suppressed(
        &self,
        host: &str,
        host_key: &str,
        remote_root: &str,
        phase: &str,
        message: Option<String>,
    ) -> DesktopRemoteSshHostState {
        self.set_phase_inner(host, host_key, remote_root, phase, message, false, true)
    }

    fn set_phase_inner(
        &self,
        host: &str,
        host_key: &str,
        remote_root: &str,
        phase: &str,
        message: Option<String>,
        increment_epoch: bool,
        auto_reconnect_suppressed: bool,
    ) -> DesktopRemoteSshHostState {
        let local_port = if phase == "connected" {
            self.sessions
                .lock()
                .ok()
                .and_then(|s| s.get(host).map(|s| s.local_port))
        } else {
            None
        };
        let Ok(mut live) = self.live_hosts.lock() else {
            return DesktopRemoteSshHostState {
                host: host.to_string(),
                host_key: Some(host_key.to_string()),
                epoch: if increment_epoch { 1 } else { 0 },
                remote_root: remote_root.to_string(),
                phase: phase.to_string(),
                message,
                local_port,
                auto_reconnect_suppressed,
            };
        };
        let idx = match live.iter().position(|h| h.host == host) {
            Some(i) => i,
            None => {
                live.push(DesktopRemoteSshHostState {
                    host: host.to_string(),
                    host_key: None,
                    epoch: 0,
                    remote_root: String::new(),
                    phase: String::new(),
                    message: None,
                    local_port: None,
                    auto_reconnect_suppressed: false,
                });
                live.len() - 1
            }
        };
        let h = &mut live[idx];
        h.host_key = Some(host_key.to_string());
        h.remote_root = remote_root.to_string();
        h.phase = phase.to_string();
        h.message = message;
        h.local_port = local_port;
        h.auto_reconnect_suppressed = auto_reconnect_suppressed;
        if increment_epoch {
            h.epoch += 1;
        }
        let snapshot = h.clone();
        drop(live);
        self.notify_state_change();
        snapshot
    }

    /// Files `scripts/stage-remote-install.ts` staged: the bundle, the dependency pack and
    /// `identity.json`. Packaged apps carry them as the `remote-install` resource.
    fn install_dir(&self) -> Result<PathBuf, String> {
        let mut candidates: Vec<PathBuf> = std::env::var_os("SAINT_REMOTE_INSTALL_DIR")
            .map(PathBuf::from)
            .into_iter()
            .collect();
        if let Some(exe_dir) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
        {
            candidates.extend([
                exe_dir.join("remote-install"),
                exe_dir.join("resources").join("remote-install"),
                exe_dir.join("..").join("Resources").join("remote-install"),
                exe_dir
                    .join("..")
                    .join("lib")
                    .join("Saint Hyper Agent")
                    .join("remote-install"),
                exe_dir
                    .join("..")
                    .join("lib")
                    .join("Saint")
                    .join("remote-install"),
            ]);
        }
        if cfg!(debug_assertions) {
            candidates
                .push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/remote-install"));
        }
        candidates
            .into_iter()
            .find(|dir| dir.join("identity.json").is_file())
            .ok_or_else(|| {
                "This Saint build ships no remote server bundle. Run `bun run --cwd apps/desktop-rust build:remote-install`.".to_string()
            })
    }

    fn install_identity(&self) -> Result<scripts::InstallIdentity, String> {
        let path = self.install_dir()?.join("identity.json");
        let raw = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn failure_message(action: &str, run: &SshRun) -> String {
        if is_windows_missing_posix_shell_stderr(&run.stderr) {
            return format!(
                "Could not {action}: the remote SSH target appears to be Windows without a POSIX shell. Remote SSH hosts currently require Linux, macOS, or WSL."
            );
        }
        let detail = Self::tail(if run.stderr.trim().is_empty() {
            &run.stdout
        } else {
            &run.stderr
        });
        let code = run.code.map_or("signal".to_string(), |c| c.to_string());
        if detail.is_empty() {
            format!("Could not {action} (ssh exit {code}).")
        } else {
            format!("Could not {action} (ssh exit {code}): {detail}")
        }
    }

    fn tail(text: &str) -> String {
        let trimmed = text.trim();
        let chars: Vec<char> = trimmed.chars().collect();
        if chars.len() > 2000 {
            format!(
                "…{}",
                chars[chars.len() - 2000..].iter().collect::<String>()
            )
        } else {
            trimmed.to_string()
        }
    }

    /// A bare `ssh` command, with login-shell PATH on macOS and System32 OpenSSH + hidden window on Windows.
    fn ssh_program() -> Command {
        #[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(unused_mut))]
        let mut cmd = Command::new(resolve_ssh_executable());
        #[cfg(test)]
        if let Some(config) = std::env::var_os("SAINT_TEST_SSH_CONFIG") {
            cmd.arg("-F").arg(config);
        }
        #[cfg(target_os = "macos")]
        if let Some(path) = hydrated_macos_ssh_path() {
            cmd.env("PATH", path);
        }
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        cmd
    }

    fn ssh_command(entry: &DesktopRemoteSshSavedHost) -> Command {
        let mut cmd = Self::ssh_program();
        cmd.args(SSH_BASE_OPTIONS);
        cmd.args(Self::ssh_connection_option_args(entry));
        cmd
    }

    fn run_script(
        &self,
        entry: &DesktopRemoteSshSavedHost,
        script: &str,
        timeout: Duration,
    ) -> Result<SshRun, String> {
        self.run_ssh(
            entry,
            scripts::LOGIN_SHELL_COMMAND,
            SshInput::Text(script.to_string()),
            timeout,
        )
    }

    /// Runs one remote command with `input` on its stdin and collects its output. When ssh
    /// refused a key this host's config names as too open, tightens it and runs once more.
    fn run_ssh(
        &self,
        entry: &DesktopRemoteSshSavedHost,
        remote_command: &str,
        input: SshInput,
        timeout: Duration,
    ) -> Result<SshRun, String> {
        let run = self.run_ssh_once(entry, remote_command, &input, timeout)?;
        if Self::fix_key_permissions(entry, &run.stderr) {
            return self.run_ssh_once(entry, remote_command, &input, timeout);
        }
        Ok(run)
    }

    /// ssh refuses a private key others can read ("bad permissions") and then fails every
    /// connect. Only a key this host's own ssh config names is touched: stderr can carry a
    /// server banner, which must not choose the file.
    fn fix_key_permissions(entry: &DesktopRemoteSshSavedHost, stderr: &str) -> bool {
        let Some(key) = stderr
            .split("Load key \"")
            .nth(1)
            .and_then(|rest| rest.split_once("\": bad permissions"))
            .map(|(path, _)| path.to_string())
        else {
            return false;
        };
        let home = dirs::home_dir().unwrap_or_default();
        let resolve = |p: &str| {
            let p = match p.strip_prefix("~/") {
                Some(rest) => home.join(rest),
                None => PathBuf::from(p),
            };
            std::fs::canonicalize(&p).unwrap_or(p)
        };
        let Ok(output) = Self::ssh_command(entry)
            .args(["-G", "--", &entry.host])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        let target = resolve(&key);
        let configured = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|l| l.trim().strip_prefix("identityfile "))
            .any(|file| resolve(file) == target);
        if !configured {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)) {
                eprintln!("[remote-ssh] could not fix permissions of {key}: {e}");
                return false;
            }
            eprintln!("[remote-ssh] set {key} to owner-only (ssh refused it as too open)");
            true
        }
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            // Resolve the current user's SID (locale-independent) and restrict the key file's
            // ACL to read-only for the owner, mirroring `chmod 0600` on Unix.
            let sid = Command::new("whoami")
                .args(["/user", "/fo", "csv", "/nh"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(0x0800_0000)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| {
                    let text = String::from_utf8_lossy(&o.stdout);
                    let line = text.lines().next()?.trim();
                    let sid = line.rsplit(',').next()?.trim().trim_matches('"');
                    (sid.starts_with("S-1-") && sid.len() >= 8).then(|| sid.to_string())
                });
            let Some(sid) = sid else {
                return false;
            };
            let grant = format!("*{sid}:(R)");
            let status = Command::new("icacls")
                .args([key.as_str(), "/inheritance:r", "/grant:r", grant.as_str()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(0x0800_0000)
                .status();
            match status {
                Ok(s) if s.success() => {
                    eprintln!("[remote-ssh] restricted ACL of {key} to owner-only");
                    true
                }
                Ok(s) => {
                    eprintln!("[remote-ssh] icacls failed for {key} (exit {s})");
                    false
                }
                Err(e) => {
                    eprintln!("[remote-ssh] could not run icacls for {key}: {e}");
                    false
                }
            }
        }
        #[cfg(all(not(unix), not(target_os = "windows")))]
        false
    }

    /// Saint's own directory for control sockets, or None where sharing is off (Windows
    /// OpenSSH has no ControlMaster) or no safe directory fits within the OS socket limit.
    fn control_dir(&self) -> Option<PathBuf> {
        if cfg!(windows) {
            return None;
        }
        let dir = self.paths.state_dir.join("ssh");
        if let Some(valid) = Self::prepare_control_dir(&dir) {
            return Some(valid);
        }
        #[cfg(unix)]
        {
            let uid = unsafe { libc::geteuid() };
            let fallback = PathBuf::from(format!("/tmp/saint-ssh-{uid}"));
            return Self::prepare_control_dir(&fallback);
        }
        #[cfg(not(unix))]
        None
    }

    fn prepare_control_dir(dir: &Path) -> Option<PathBuf> {
        // `%C` expands to 40 hex digits; OpenSSH appends `.XXXXXXXXXXXXXXXX` (+17 bytes) while binding.
        let len = dir.to_str()?.trim_end_matches('/').len() + 1 + 40;
        if len > MAX_CONTROL_PATH_LENGTH {
            return None;
        }
        std::fs::create_dir_all(dir).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = std::fs::symlink_metadata(dir).ok()?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return None;
            }
            if meta.uid() != unsafe { libc::geteuid() } {
                return None;
            }
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        Some(dir.to_path_buf())
    }

    /// `ControlPath` pattern (`<dir>/%C`) for shared connections, or None where sharing is off.
    fn control_path(&self) -> Option<String> {
        let dir = self.control_dir()?;
        Some(format!("{}/%C", dir.to_str()?.trim_end_matches('/')))
    }

    /// The literal socket of `entry`'s shared master: `<dir>/%C` resolved by `ssh -G` with the
    /// same options the master starts with, so both name the same file. None where sharing is
    /// off, or when ssh resolves it outside Saint's own directory.
    fn resolve_control_path(&self, entry: &DesktopRemoteSshSavedHost) -> Option<PathBuf> {
        let pattern = self.control_path()?;
        let resolved = Self::ssh_command(entry)
            .args([
                "-o",
                &format!("ControlPath={pattern}"),
                "-G",
                "--",
                &entry.host,
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .and_then(|output| {
                parse_resolved_control_path(&String::from_utf8_lossy(&output.stdout))
            })
            .filter(|socket| {
                self.control_dir()
                    .is_some_and(|dir| is_stale_control_socket_candidate(socket, &dir))
            });
        if resolved.is_none() {
            eprintln!(
                "[remote-ssh] could not resolve the shared-connection socket for {}",
                entry.host
            );
        }
        resolved
    }

    /// The socket of this desktop's master to `host`, resolved when it started.
    fn master_control_path(&self, host: &str) -> Option<PathBuf> {
        self.masters
            .lock()
            .ok()?
            .get(host)
            .and_then(|master| master.control_path.clone())
    }

    /// `ssh -O <command>` arguments for the master on the literal `control_path`. `-F /dev/null`
    /// keeps the user's ssh config out: with it loaded, the mux client sends every
    /// Local/Remote/DynamicForward it names along with `forward`/`cancel`, so one config forward
    /// whose port was taken failed Saint's own. A literal socket needs no `%C` expansion, so no
    /// -p/-l/-i either.
    fn control_request_args(control_path: &Path, host: &str, extra: &[&str]) -> Vec<String> {
        let mut args: Vec<String> = ["-F", "/dev/null", "-o", "BatchMode=yes", "-o"]
            .into_iter()
            .map(String::from)
            .collect();
        args.push(control_path_option(control_path));
        args.extend(extra.iter().map(|arg| arg.to_string()));
        args.push("--".to_string());
        args.push(host.to_string());
        args
    }

    /// Arguments of an `ssh -N` ControlMaster on `control_path`. ClearAllForwardings keeps the
    /// user's config forwards out of the connection; Saint adds its own by control request.
    fn master_args(entry: &DesktopRemoteSshSavedHost, control_path: &Path) -> Vec<String> {
        let mut args: Vec<String> = SSH_BASE_OPTIONS.iter().map(|s| s.to_string()).collect();
        args.extend(Self::ssh_connection_option_args(entry));
                args.extend([
            "-o".to_string(),
            TUNNEL_COMPRESSION.to_string(),
            "-o".to_string(),
            "ClearAllForwardings=yes".to_string(),
            "-o".to_string(),
            control_path_option(control_path),
            "-o".to_string(),
            "ControlMaster=yes".to_string(),
            "-o".to_string(),
            "ControlPersist=no".to_string(),
            "-N".to_string(),
            "--".to_string(),
            entry.host.clone(),
        ]);
        args
    }

    /// Arguments of a plain `ssh -N -L` tunnel, for where there is no ControlMaster (Windows
    /// OpenSSH). ClearAllForwardings would drop its own `-L` too, so config forwards still
    /// load; ExitOnForwardFailure=no keeps one whose port is taken from ending the tunnel (our
    /// own forward is proven by `ready`).
    fn plain_tunnel_args_to(
        entry: &DesktopRemoteSshSavedHost,
        local_port: u16,
        remote_host: &str,
        remote_port: u16,
    ) -> Vec<String> {
        let mut args: Vec<String> = SSH_BASE_OPTIONS.iter().map(|s| s.to_string()).collect();
        args.extend(Self::ssh_connection_option_args(entry));
                args.extend([
            "-o".to_string(),
                        "ControlMaster=no".to_string(),
            "-o".to_string(),
            "ControlPath=none".to_string(),
            "-o".to_string(),
            "ExitOnForwardFailure=no".to_string(),
            "-N".to_string(),
            "-L".to_string(),
            Self::forward_spec_for_host(local_port, remote_host, remote_port),
            "--".to_string(),
            entry.host.clone(),
        ]);
        args
    }

    fn forward_spec_for_host(local_port: u16, remote_host: &str, remote_port: u16) -> String {
        format!("127.0.0.1:{local_port}:{remote_host}:{remote_port}")
    }

    /// Runs a short control request against the host's master (its stored socket, else one
    /// resolved now, e.g. for a master left by an older Saint). Never opens a connection.
    fn control_request(
        &self,
        entry: &DesktopRemoteSshSavedHost,
        extra: &[&str],
    ) -> Result<(), String> {
        let socket = self
            .master_control_path(&entry.host)
            .or_else(|| self.resolve_control_path(entry))
            .ok_or_else(|| "no shared-connection socket".to_string())?;
        Self::control_request_at(&socket, &entry.host, extra)
    }

    /// Runs `ssh -F /dev/null -O <command>` against the master on `socket`; Err carries ssh's
    /// stderr.
    fn control_request_at(socket: &Path, host: &str, extra: &[&str]) -> Result<(), String> {
        let mut child = Self::ssh_program()
            .args(Self::control_request_args(socket, host, extra))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("Failed to start ssh: {err}"))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if status.success() {
                        return Ok(());
                    }
                    let mut stderr = String::new();
                    if let Some(mut pipe) = child.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut pipe, &mut stderr);
                    }
                    let code = status
                        .code()
                        .map_or("signal".to_string(), |c| c.to_string());
                    return Err(format!("ssh exit {code}: {}", Self::tail(&stderr)));
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                _ => {
                    Self::kill_and_reap(child);
                    return Err("ssh control request timed out".to_string());
                }
            }
        }
    }

    /// Logs a failed forward request. When ssh's error names a port Saint did not ask for, a
    /// forward from the user's ssh config is the cause; that is explained once per host and
    /// port instead of on every reconnect.
    fn log_forward_failure(&self, host: &str, local_port: u16, remote_port: u16, error: &str) {
        let Some(port) = foreign_forward_port(error, local_port, remote_port) else {
            eprintln!("[remote-ssh] {host} could not forward port {remote_port}: {error}");
            return;
        };
        let first = self
            .logged_forward_conflicts
            .lock()
            .map(|mut logged| logged.insert((host.to_string(), port)))
            .unwrap_or(true);
        if first {
            eprintln!(
                "[remote-ssh] {host}: a forward of port {port} from your ssh config conflicts with \
                 Saint's forward of port {remote_port} (port {port} is likely already in use). \
                 Remove or rename that LocalForward/RemoteForward/DynamicForward for {host} in \
                 your ssh config: {error}"
            );
        }
    }

    /// Whether this desktop's own master to `host` is running.
    fn master_alive(&self, host: &str) -> bool {
        self.masters
            .lock()
            .ok()
            .and_then(|mut masters| masters.get_mut(host).map(SshProcess::is_running))
            .unwrap_or(false)
    }

    /// Ends this desktop's tunnel and master to `host`, so the next connect starts clean.
    fn drop_host_connection(&self, host: &str) {
        if let Some(child) = self.tunnels.lock().ok().and_then(|mut t| t.remove(host)) {
            Self::kill_and_reap(child);
        }
        self.close_master(host);
    }

    /// Ends this desktop's master to `host`, which closes every forward it holds. Those are
    /// forgotten too: the next master does not carry them, however alive it is.
    fn close_master(&self, host: &str) {
        let master = self.masters.lock().ok().and_then(|mut m| m.remove(host));
        if let Ok(mut forwards) = self.port_forwards.lock() {
            forwards.retain(|(forwarded, _), (_, _, own)| forwarded != host || own.is_some());
        }
        if let Some(master) = master {
            Self::kill_and_reap(master);
        }
    }

    /// Keeps exactly one SSH connection per host: an `ssh -N` ControlMaster this desktop owns
    /// (not `-f`, so it is never orphaned) that scripts and forwards multiplex over. A dead or
    /// unresponsive one is replaced; a master left by an older Saint is asked to exit first.
    /// A failure only means scripts and the tunnel connect on their own.
    fn ensure_control_master(&self, entry: &DesktopRemoteSshSavedHost) {
        if self.control_dir().is_none() {
            return;
        }
        // Two connects racing on the same host would both start a master; the loser cannot bind
        // the socket and lingers as a plain connection (see remove_stale_control_socket).
        let host = entry.host.as_str();
        // A disconnect, stop or forget while the master comes up ends the wait at once.
        let generation = self.generation(host);
        let master_lock = control_master_lock_for(host);
        let _guard = master_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.master_alive(host) {
            if self.control_request(entry, &["-O", "check"]).is_ok() {
                return;
            }
            eprintln!("[remote-ssh] {host} shared connection stopped answering; replacing it");
        }
        self.close_master(host);
        // Resolved once for this master; every `-O` request then names the socket directly.
        let Some(socket) = self.resolve_control_path(entry) else {
            return;
        };
        let answers = || Self::control_request_at(&socket, host, &["-O", "check"]).is_ok();
        if answers() {
            // Not this desktop's (a detached master from an older Saint): ask it to exit and
            // wait briefly until its socket actually stops answering before binding a new one,
            // otherwise the new `ssh -M` hits EADDRINUSE and hangs until the 20s deadline.
            let _ = Self::control_request_at(&socket, host, &["-O", "exit"]);
            let exit_deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < exit_deadline && self.generation(host) == generation {
                if !answers() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        self.remove_stale_control_socket(entry, &socket);
        let askpass = self.start_askpass_session(host);
        let mut cmd = Self::ssh_program();
        if let Some(ref session) = askpass {
            session.apply_to_command(&mut cmd);
        }
        cmd.args(Self::master_args(entry, &socket))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                eprintln!("[remote-ssh] {host} could not start the shared connection: {err}");
                return;
            }
        };
        let mut deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if self.passphrases.has_pending_prompt_for(host) {
                deadline = Instant::now() + Duration::from_secs(20);
            }
            if let Ok(Some(status)) = child.try_wait() {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = std::io::Read::read_to_string(&mut pipe, &mut stderr);
                }
                if !status.success()
                    && askpass
                        .as_ref()
                        .is_some_and(AskpassSession::used_cached_without_prompt)
                    && is_ssh_auth_or_passphrase_failure(&stderr)
                {
                    self.passphrases.clear_passphrase(host);
                }
                eprintln!(
                    "[remote-ssh] no shared connection to {host} (exit {:?}): {}",
                    status.code(),
                    Self::tail(&stderr)
                );
                return;
            }
            if self.generation(host) != generation {
                Self::kill_and_reap(child);
                return;
            }
            if answers() {
                break;
            }
            if Instant::now() >= deadline {
                Self::kill_and_reap(child);
                eprintln!("[remote-ssh] {host} shared connection did not come up in time");
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        if let Some(pipe) = child.stderr.take() {
            let log_host = host.to_string();
            std::thread::spawn(move || {
                use std::io::{BufRead, BufReader};
                let mut logged = 0usize;
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() && logged < 50 {
                        eprintln!("[remote-ssh] {log_host} shared connection: {trimmed}");
                        logged += 1;
                    }
                }
            });
        }
        let master = SshProcess {
            child,
            control_path: Some(socket),
            owns_control_path: false,
        };
        if self.generation(host) != generation {
            // Disconnected while it came up: do not leave a login behind.
            Self::kill_and_reap(master);
            return;
        }
        if let Some(prev) = self
            .masters
            .lock()
            .ok()
            .and_then(|mut m| m.insert(host.to_string(), master))
        {
            Self::kill_and_reap(prev);
        }
    }

    /// Adds `-L local → 127.0.0.1:remote` to the host's master and waits until `ready(local)` holds.
    fn forward_via_master(
        &self,
        entry: &DesktopRemoteSshSavedHost,
        local_port: u16,
        remote_port: u16,
        ready: impl Fn(u16) -> bool,
    ) -> Result<(), String> {
        self.forward_via_master_to(entry, local_port, "127.0.0.1", remote_port, ready)
    }

    /// Adds `-L local → remote_host:remote` to the host's master and waits until `ready(local)` holds.
    fn forward_via_master_to(
        &self,
        entry: &DesktopRemoteSshSavedHost,
        local_port: u16,
        remote_host: &str,
        remote_port: u16,
        ready: impl Fn(u16) -> bool,
    ) -> Result<(), String> {
        let spec = Self::forward_spec_for_host(local_port, remote_host, remote_port);
        if let Err(error) = self.control_request(entry, &["-O", "forward", "-L", &spec]) {
            self.log_forward_failure(&entry.host, local_port, remote_port, &error);
            return Err(format!(
                "The shared SSH connection to {} could not forward port {remote_port}.",
                entry.host
            ));
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        let generation = self.generation(&entry.host);
        loop {
            if self.generation(&entry.host) != generation {
                self.cancel_master_forward_to(entry, local_port, remote_host, remote_port);
                return Err(CONNECT_CANCELLED.to_string());
            }
            if ready(local_port) {
                return Ok(());
            }
            if !self.master_alive(&entry.host) || Instant::now() >= deadline {
                self.cancel_master_forward_to(entry, local_port, remote_host, remote_port);
                return Err(format!(
                    "The SSH tunnel to {} did not reach the remote server.",
                    entry.host
                ));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// Drops one `-L` (IPv4 loopback target) from the host's master; a no-op when there is no master.
    fn cancel_master_forward(
        &self,
        entry: &DesktopRemoteSshSavedHost,
        local_port: u16,
        remote_port: u16,
    ) {
        self.cancel_master_forward_to(entry, local_port, "127.0.0.1", remote_port);
    }

    /// Drops one `-L` for `remote_host` from the host's master; a no-op when there is no master.
    fn cancel_master_forward_to(
        &self,
        entry: &DesktopRemoteSshSavedHost,
        local_port: u16,
        remote_host: &str,
        remote_port: u16,
    ) {
        if !self.master_alive(&entry.host) {
            return;
        }
        let spec = Self::forward_spec_for_host(local_port, remote_host, remote_port);
        let _ = self.control_request(entry, &["-O", "cancel", "-L", &spec]);
    }

    /// Removes the control socket of a master that died without cleaning up (killed,
    /// crashed, or the machine slept). With that file in place a new `ControlMaster=yes`
    /// cannot bind it, so ssh disables multiplexing and the `-f -N` process stays as a plain
    /// connection that never exits: every reconnect leaked one more login to the host until
    /// the server started dropping sessions. Only a socket that refuses connections inside
    /// Saint's own `ssh` directory is removed, so a live master is never touched.
    fn remove_stale_control_socket(&self, entry: &DesktopRemoteSshSavedHost, socket: &Path) {
        let Some(control_dir) = self.control_dir() else {
            return;
        };
        if is_stale_control_socket_candidate(socket, &control_dir)
            && remove_refusing_socket(socket)
        {
            eprintln!(
                "[remote-ssh] removed stale shared-connection socket for {}",
                entry.host
            );
        }
    }

    /// Removes sockets of private tunnel masters that ended without cleaning up (Saint itself
    /// was killed). Their names are never reused, so nothing else would ever remove them.
    fn remove_stale_private_sockets(dir: &Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for socket in entries.filter_map(Result::ok).map(|e| e.path()) {
            let private = socket
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.len() == PRIVATE_CONTROL_SOCKET_NAME_LENGTH);
            if private && is_stale_control_socket_candidate(&socket, dir) {
                remove_refusing_socket(&socket);
            }
        }
    }

    fn run_ssh_once(
        &self,
        entry: &DesktopRemoteSshSavedHost,
        remote_command: &str,
        input: &SshInput,
        timeout: Duration,
    ) -> Result<SshRun, String> {
        let _askpass = self.start_askpass_session(&entry.host);
        let mut cmd = Self::ssh_program();
        if let Some(ref session) = _askpass {
            session.apply_to_command(&mut cmd);
        }
        cmd.args(SSH_BASE_OPTIONS);
        cmd.args(Self::ssh_connection_option_args(entry));
        // ControlMaster=no uses a live shared connection and connects alone otherwise.
        if let Some(path) = self.control_path() {
            cmd.args([
                "-o".to_string(),
                "ControlMaster=no".to_string(),
                "-o".to_string(),
                format!("ControlPath={path}"),
            ]);
        }
        cmd.args([
            "-o",
            "ClearAllForwardings=yes",
            "--",
            &entry.host,
            remote_command,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "The ssh command was not found on this computer.".to_string()
            } else {
                format!("Failed to start ssh: {e}")
            }
        })?;
        let mut stdin = child.stdin.take();
        // A remote that exits early closes stdin; its exit code and stderr report why.
        let input = input.clone();
        let writer = std::thread::spawn(move || {
            let Some(pipe) = stdin.as_mut() else { return };
            let _ = match input {
                SshInput::Text(text) => std::io::Write::write_all(pipe, text.as_bytes()),
                SshInput::File(path) => std::fs::File::open(path)
                    .and_then(|mut file| std::io::copy(&mut file, pipe).map(|_| ())),
            };
        });
        let read = |pipe: Option<Box<dyn std::io::Read + Send>>| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut p) = pipe {
                    let _ = p.read_to_end(&mut buf);
                }
                String::from_utf8_lossy(&buf).into_owned()
            })
        };
        let stdout = read(
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
        );
        let stderr = read(
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
        );
        let mut deadline = Instant::now() + timeout;
        // A disconnect or stop while this runs ends it at once (a stop's own scripts start later).
        let generation = self.generation(&entry.host);
        let mut cancelled = false;
        let status = loop {
            if self.passphrases.has_pending_prompt_for(&entry.host) {
                deadline = Instant::now() + timeout;
            }
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if self.generation(&entry.host) != generation => {
                    cancelled = true;
                    Self::kill_and_reap(child);
                    break None;
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100))
                }
                _ => {
                    // Killing ssh ends the remote shell's stdin; the next install clears what it left.
                    Self::kill_and_reap(child);
                    break None;
                }
            }
        };
        let _ = writer.join();
        let run = SshRun {
            code: status.and_then(|s| s.code()),
            stdout: stdout.join().unwrap_or_default(),
            stderr: stderr.join().unwrap_or_default(),
        };
        if cancelled {
            return Err(CONNECT_CANCELLED.to_string());
        }
        if status.is_none() {
            return Err(format!(
                "ssh to {} timed out.\n{}",
                entry.host,
                Self::tail(&run.stderr)
            ));
        }
        if run.code != Some(0)
            && _askpass
                .as_ref()
                .is_some_and(AskpassSession::used_cached_without_prompt)
            && is_ssh_auth_or_passphrase_failure(&run.stderr)
        {
            self.passphrases.clear_passphrase(&entry.host);
        }
        Ok(run)
    }

    /// Opens a tunnel of its own for a host without a shared master and waits until
    /// `ready(local_port)` holds. Where ControlMaster works it is a private master (isolated
    /// from `~/.ssh/config` multiplexing so a master expiry never tears down the forward, and
    /// without the config's forwards, like the shared one) given its one `-L` by control
    /// request; elsewhere a plain `ssh -N -L` (see `plain_tunnel_args`).
    fn open_tunnel(
        &self,
        entry: &DesktopRemoteSshSavedHost,
        local_port: u16,
        remote_port: u16,
        ready: impl Fn(u16) -> bool,
    ) -> Result<SshProcess, String> {
        self.open_tunnel_to(entry, local_port, "127.0.0.1", remote_port, ready)
    }

    fn open_tunnel_to(
        &self,
        entry: &DesktopRemoteSshSavedHost,
        local_port: u16,
        remote_host: &str,
        remote_port: u16,
        ready: impl Fn(u16) -> bool,
    ) -> Result<SshProcess, String> {
        let mut deadline = Instant::now() + Duration::from_secs(30);
        let generation = self.generation(&entry.host);
        let _askpass = self.start_askpass_session(&entry.host);
        let mut tunnel = match self.control_dir() {
            Some(dir) => self.start_private_master_to(
                entry,
                &dir,
                local_port,
                remote_host,
                remote_port,
                deadline,
                generation,
                _askpass.as_ref(),
            )?,
            None => {
                let mut cmd = Self::ssh_program();
                if let Some(ref session) = _askpass {
                    session.apply_to_command(&mut cmd);
                }
                cmd.args(Self::plain_tunnel_args_to(
                    entry,
                    local_port,
                    remote_host,
                    remote_port,
                ))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map(SshProcess::from)
                .map_err(|err| format!("Failed to start SSH tunnel: {err}"))?
            }
        };
        loop {
            if self.passphrases.has_pending_prompt_for(&entry.host) {
                deadline = Instant::now() + Duration::from_secs(30);
            }
            if self.generation(&entry.host) != generation {
                return Err(CONNECT_CANCELLED.to_string());
            }
            if let Some(error) = Self::tunnel_exit_error(&mut tunnel, &entry.host) {
                return Err(error);
            }
            if ready(local_port) {
                // Drain stderr asynchronously so a chatty ssh never blocks on a full pipe, while
                // logging the first lines so disconnect causes appear in desktop diagnostics.
                if let Some(pipe) = tunnel.child.stderr.take() {
                    let log_host = entry.host.clone();
                    std::thread::spawn(move || {
                        use std::io::{BufRead, BufReader};
                        let mut reader = BufReader::new(pipe);
                        let mut line = String::new();
                        let mut logged = 0usize;
                        while let Ok(n) = reader.read_line(&mut line) {
                            if n == 0 {
                                break;
                            }
                            let trimmed = line.trim();
                            if !trimmed.is_empty() && logged < 50 {
                                eprintln!("[remote-ssh] {log_host} tunnel stderr: {trimmed}");
                                logged += 1;
                            }
                            line.clear();
                        }
                    });
                }
                return Ok(tunnel);
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "The SSH tunnel to {} did not reach the remote server.",
                    entry.host
                ));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// Starts a master of the tunnel's own on a fresh socket in Saint's `ssh` directory (hex
    /// named, so a leftover is still cleaned like a shared one) and adds the `-L` to it. The
    /// returned process ends the master and removes the socket when dropped.
    fn start_private_master_to(
        &self,
        entry: &DesktopRemoteSshSavedHost,
        dir: &Path,
        local_port: u16,
        remote_host: &str,
        remote_port: u16,
        mut deadline: Instant,
        generation: u64,
        askpass: Option<&AskpassSession>,
    ) -> Result<SshProcess, String> {
        Self::remove_stale_private_sockets(dir);
        let socket = dir.join(Uuid::new_v4().simple().to_string());
        let mut cmd = Self::ssh_program();
        if let Some(session) = askpass {
            session.apply_to_command(&mut cmd);
        }
        let child = cmd
            .args(Self::master_args(entry, &socket))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("Failed to start SSH tunnel: {err}"))?;
        let mut tunnel = SshProcess {
            child,
            control_path: Some(socket.clone()),
            owns_control_path: true,
        };
        let host = entry.host.as_str();
        loop {
            if self.passphrases.has_pending_prompt_for(host) {
                deadline = Instant::now() + Duration::from_secs(30);
            }
            if self.generation(host) != generation {
                return Err(CONNECT_CANCELLED.to_string());
            }
            if let Some(error) = Self::tunnel_exit_error(&mut tunnel, host) {
                return Err(error);
            }
            if Self::control_request_at(&socket, host, &["-O", "check"]).is_ok() {
                break;
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "The SSH tunnel to {host} did not reach the remote server."
                ));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let spec = Self::forward_spec_for_host(local_port, remote_host, remote_port);
        if let Err(error) = Self::control_request_at(&socket, host, &["-O", "forward", "-L", &spec])
        {
            self.log_forward_failure(host, local_port, remote_port, &error);
            return Err(format!(
                "The SSH tunnel to {host} did not reach the remote server."
            ));
        }
        Ok(tunnel)
    }

    /// The error for a tunnel whose ssh has exited, with the tail of its stderr.
    fn tunnel_exit_error(tunnel: &mut SshProcess, host: &str) -> Option<String> {
        let status = tunnel.try_wait().ok()??;
        let mut stderr = String::new();
        if let Some(mut pipe) = tunnel.child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut pipe, &mut stderr);
        }
        let code = status
            .code()
            .map_or("signal".to_string(), |c| c.to_string());
        Some(format!(
            "SSH tunnel to {host} exited (code {code}): {}",
            Self::tail(&stderr)
        ))
    }

    /// `GET /health` on a loopback port, without any proxy.
    fn answers_health(port: u16, timeout: Duration) -> bool {
        use std::io::{Read, Write};
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, timeout) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        if stream
            .write_all(b"GET /health HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .is_err()
        {
            return false;
        }
        let mut head = [0u8; 16];
        let mut read = 0;
        while read < head.len() {
            match stream.read(&mut head[read..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => read += n,
            }
        }
        let line = String::from_utf8_lossy(&head[..read]);
        line.starts_with("HTTP/1.") && line.get(9..10) == Some("2")
    }

    pub fn disconnect(&self, host: &str) -> Result<(), String> {
        self.disconnect_inner(host, true)
    }

    fn disconnect_inner(&self, host: &str, transition_to_idle: bool) -> Result<(), String> {
        let trimmed = host.trim();
        if !Self::is_valid_ssh_target(trimmed) {
            return Err("Unknown SSH host.".to_string());
        }
        self.cancel_connects(trimmed);
        self.passphrases.cancel_for_host(trimmed);
        self.close_port_forwards(Some(trimmed));
        let removed_child = self
            .tunnels
            .lock()
            .ok()
            .and_then(|mut tunnels| tunnels.remove(trimmed));
        if let Some(child) = removed_child {
            Self::kill_and_reap(child);
        }
        self.close_master(trimmed);
        if let Ok(mut saved) = self.saved_hosts.lock() {
            for entry in saved.iter_mut() {
                if entry.host == trimmed {
                    entry.auto_connect = Some(false);
                }
            }
            self.persist_saved_hosts(&saved);
        }
        if transition_to_idle {
            if let Ok(mut live) = self.live_hosts.lock() {
                if let Some(entry) = live.iter_mut().find(|h| h.host == trimmed) {
                    entry.phase = "idle".to_string();
                    entry.local_port = None;
                    entry.message = None;
                    entry.auto_reconnect_suppressed = true;
                }
            }
            self.notify_state_change();
        }
        Ok(())
    }

    pub fn stop_server(&self, input: DesktopRemoteSshSavedHost) -> Result<(), String> {
        let host = input.host.trim().to_string();
        // Tear down the tunnel without flashing an intermediate `idle` state before `stopping`.
        self.disconnect_inner(&host, false)?;
        let saved_entry = self
            .saved_hosts
            .lock()
            .ok()
            .and_then(|g| g.iter().find(|h| h.host == host).cloned());
        let resolved_host_key = input
            .host_key
            .clone()
            .filter(|k| !k.is_empty())
            .or_else(|| {
                saved_entry
                    .as_ref()
                    .and_then(|s| s.host_key.clone())
                    .filter(|k| !k.is_empty())
            })
            .or_else(|| self.host_key_for_host(&host));
        let mut merged = DesktopRemoteSshSavedHost {
            host: host.clone(),
            remote_root: None,
            host_key: resolved_host_key,
            auto_connect: input.auto_connect,
            label: input.label,
            user: input
                .user
                .or_else(|| saved_entry.as_ref().and_then(|s| s.user.clone())),
            port: input
                .port
                .or_else(|| saved_entry.as_ref().and_then(|s| s.port)),
            identity_file: input
                .identity_file
                .or_else(|| saved_entry.as_ref().and_then(|s| s.identity_file.clone())),
            has_saved_passphrase: None,
        };
        let host_key = merged.host_key.clone().unwrap_or_default();
        let initial_root = input
            .remote_root
            .as_deref()
            .and_then(Self::normalize_remote_root)
            .or_else(|| {
                saved_entry
                    .as_ref()
                    .and_then(|s| s.remote_root.clone())
            })
            .unwrap_or_else(|| self.default_client_remote_root());
        self.set_phase(&host, &host_key, &initial_root, "stopping", None);
        let remote_root = match input.remote_root.as_deref().filter(|r| !r.is_empty()) {
            Some(raw) => match Self::normalize_remote_root(raw) {
                Some(root) => root,
                None => {
                    let message =
                        "The remote folder must be a relative path inside the home folder."
                            .to_string();
                    self.set_phase_suppressed(
                        &host,
                        &host_key,
                        &initial_root,
                        "error",
                        Some(message.clone()),
                    );
                    return Err(message);
                }
            },
            None => match self.resolve_default_root(&merged) {
                Ok(root) => root,
                Err(message) => {
                    self.set_phase_suppressed(
                        &host,
                        &host_key,
                        &initial_root,
                        "error",
                        Some(message.clone()),
                    );
                    return Err(message);
                }
            },
        };
        merged.remote_root = Some(remote_root.clone());
        if remote_root != initial_root {
            self.set_phase(&host, &host_key, &remote_root, "stopping", None);
        }
        // A connect already past its last check may still be starting the server; wait for it
        // (disconnect above made it give up at its next step) so the stop runs last.
        let host_lock = self.connect_lock_for(&host);
        let result = host_lock
            .lock()
            .map_err(|e| e.to_string())
            .and_then(|_serial| self.run_stop(&merged, &remote_root));
        match &result {
            Ok(()) => self.set_phase(&host, &host_key, &remote_root, "idle", None),
            Err(message) => self.set_phase_suppressed(
                &host,
                &host_key,
                &remote_root,
                "error",
                Some(message.clone()),
            ),
        };
        result
    }

    fn run_stop(
        &self,
        merged: &DesktopRemoteSshSavedHost,
        remote_root: &str,
    ) -> Result<(), String> {
        let host = merged.host.clone();
        let identity = self.install_identity()?;
        let target = scripts::Target {
            remote_root,
            store_root: DEFAULT_REMOTE_ROOT,
            identity: &identity,
        };
        let run = self.run_script(merged, &scripts::stop_script(&target)?, STOP_TIMEOUT)?;
        if !scripts::has_report(&run.stdout, "stopped") {
            return Err(Self::failure_message("stop the remote server", &run));
        }
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.remove(&host);
        }
        Ok(())
    }

    /// Per-desktop default remote folder (`<store>/clients/<client_id>`).
    /// Each desktop runs its own tmux session, server process, auth token, and SQLite home
    /// while still sharing the version/dependency store under `DEFAULT_REMOTE_ROOT`.
    fn default_client_remote_root(&self) -> String {
        format!("{DEFAULT_REMOTE_ROOT}/clients/{}", self.client_id)
    }

    fn resolve_default_root(&self, _entry: &DesktopRemoteSshSavedHost) -> Result<String, String> {
        Ok(self.default_client_remote_root())
    }

    /// Uploads this host's scanner pack when it lacks this pack version. The scanners are
    /// optional: a failure is logged and the server still starts without them.
    fn install_scanners(
        &self,
        entry: &DesktopRemoteSshSavedHost,
        target: &scripts::Target,
        probe: &scripts::ProbeReport,
    ) {
        if target.identity.scanners_version.is_none() || probe.scanners_installed {
            return;
        }
        let Some(platform) = probe.platform.as_deref() else {
            return;
        };
        let Ok(dir) = self.install_dir() else { return };
        let pack = dir.join(format!("scanner-{platform}.tar.gz"));
        if !pack.is_file() {
            return;
        }
        let result = (|| {
            eprintln!(
                "[remote-ssh] {} uploading the scanner pack ({platform})",
                entry.host
            );
            let upload = self.run_ssh(
                entry,
                &scripts::scanner_upload_command(target, platform)?,
                SshInput::File(pack.clone()),
                UPLOAD_TIMEOUT,
            )?;
            if upload.code != Some(0) {
                return Err(Self::failure_message("upload", &upload));
            }
            let install = self.run_script(
                entry,
                &scripts::scanner_install_script(target, platform)?,
                INSTALL_TIMEOUT,
            )?;
            if !scripts::has_report(&install.stdout, "scanners") {
                return Err(Self::failure_message("install", &install));
            }
            Ok(())
        })();
        if let Err(message) = result {
            eprintln!(
                "[remote-ssh] {} scanner pack skipped: {message}",
                entry.host
            );
        }
    }

    /// Watches tunnels and brings a dropped one back in the background.
    pub fn start_monitor(self: &std::sync::Arc<Self>) {
        let weak = std::sync::Arc::downgrade(self);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(2));
            let Some(manager) = weak.upgrade() else {
                return;
            };
            for host in manager.reconcile_tunnels() {
                let worker = std::sync::Arc::clone(&manager);
                std::thread::spawn(move || worker.run_reconnect(&host));
            }
        });
    }

    fn still_reconnecting(&self, host: &str) -> bool {
        self.host_state(host)
            .is_some_and(|h| h.phase == "reconnecting")
    }

    /// First try re-opens the tunnel to the same remote port and token, keeping the client URL
    /// and epoch. Later tries run a full connect, which reuses a live server or restarts one.
    /// A disconnect (phase leaves `reconnecting`) ends the loop.
    fn run_reconnect(&self, host: &str) {
        let Ok(mut active) = self.reconnecting.lock() else {
            return;
        };
        if !active.insert(host.to_string()) {
            return;
        }
        drop(active);
        let generation = self.generation(host);
        let mut last = String::new();
        let mut done = false;
        for (attempt, delay) in RECONNECT_BACKOFF.iter().enumerate() {
            let wake = Instant::now() + Duration::from_secs(*delay);
            while Instant::now() < wake && self.still_reconnecting(host) {
                std::thread::sleep(Duration::from_millis(200));
            }
            let host_lock = self.connect_lock_for(host);
            let Ok(_serial) = host_lock.lock() else {
                break;
            };
            if self.generation(host) != generation {
                done = true;
                break;
            }
            let (Some(state), Some(entry)) = (
                self.host_state(host).filter(|h| h.phase == "reconnecting"),
                self.saved_hosts
                    .lock()
                    .ok()
                    .and_then(|s| s.iter().find(|h| h.host == host).cloned()),
            ) else {
                done = true;
                break;
            };
            let host_key = state.host_key.clone().unwrap_or_default();
            let session = self
                .sessions
                .lock()
                .ok()
                .and_then(|s| s.get(host).map(|s| (s.local_port, s.remote_port)));
            let result = match session {
                Some((kept_local, remote)) if attempt == 0 => {
                    let target_local = if Self::local_port_available(kept_local) {
                        kept_local
                    } else {
                        Self::reserve_local_port()
                    };
                    let port_changed = target_local != kept_local;
                    let health = |port| Self::answers_health(port, Duration::from_secs(2));
                    // Bring the host's one connection back first, then forward over it.
                    self.ensure_control_master(&entry);
                    let opened = if self.master_alive(host) {
                        self.forward_via_master(&entry, target_local, remote, health)
                            .map(|()| None)
                    } else {
                        self.open_tunnel(&entry, target_local, remote, health)
                            .map(Some)
                    };
                    opened
                        .map_err(ConnectError::from_run_err)
                        .and_then(|child| {
                            if self.generation(host) != generation {
                                match child {
                                    Some(child) => Self::kill_and_reap(child),
                                    None => self.cancel_master_forward(&entry, target_local, remote),
                                }
                                return Err(ConnectError::Cancelled);
                            }
                            if let Some(child) = child {
                                if let Some(prev) = self
                                    .tunnels
                                    .lock()
                                    .ok()
                                    .and_then(|mut t| t.insert(host.to_string(), child))
                                {
                                    Self::kill_and_reap(prev);
                                }
                            }
                            if port_changed {
                                if let Ok(mut sessions) = self.sessions.lock() {
                                    if let Some(s) = sessions.get_mut(host) {
                                        s.local_port = target_local;
                                    }
                                }
                            }
                            Ok(self.set_phase_with_epoch(
                                host,
                                &host_key,
                                &state.remote_root,
                                "connected",
                                None,
                                port_changed,
                            ))
                        })
                }
                _ => self.run_connect(
                    &entry,
                    &state.remote_root,
                    &host_key,
                    true,
                    false,
                    generation,
                ),
            };
            match result {
                Ok(_) => {
                    done = true;
                    break;
                }
                Err(ConnectError::Cancelled) => {
                    done = true;
                    break;
                }
                Err(ConnectError::Incompatible(message)) => {
                    eprintln!("[remote-ssh] {host} reconnect stopped (incompatible server): {message}");
                    self.set_phase_suppressed(
                        host,
                        &host_key,
                        &state.remote_root,
                        "error",
                        Some(message),
                    );
                    done = true;
                    break;
                }
                Err(ConnectError::Transient(message)) => {
                    eprintln!(
                        "[remote-ssh] {host} reconnect {} failed: {message}",
                        attempt + 1
                    );
                    last = message;
                }
            }
        }
        if !done {
            if let Some(state) = self.host_state(host).filter(|h| h.phase == "reconnecting") {
                self.set_phase(
                    host,
                    &state.host_key.unwrap_or_default(),
                    &state.remote_root,
                    "error",
                    Some(format!("Lost the SSH tunnel to {host}: {last}")),
                );
            }
        }
        if let Ok(mut active) = self.reconnecting.lock() {
            active.remove(host);
        }
    }

    /// Reconnects every saved host the user did not disconnect, once per app run. A failure
    /// shows on that host's row; it never blocks the others. Uses `AutoConnect` so startup
    /// never kills or downgrades another desktop's server.
    pub fn auto_connect_saved_hosts(self: &std::sync::Arc<Self>) {
        let targets: Vec<DesktopRemoteSshSavedHost> = self
            .saved_hosts
            .lock()
            .map(|s| {
                s.iter()
                    .filter(|h| h.auto_connect != Some(false))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        for entry in targets {
            let manager = std::sync::Arc::clone(self);
            std::thread::spawn(move || {
                let _ = manager.auto_connect(entry);
            });
        }
    }

    pub fn forget_host(&self, host: &str) {
        let trimmed = host.trim();
        self.cancel_connects(trimmed);
        self.passphrases.cancel_for_host(trimmed);
        self.passphrases.clear_passphrase(trimmed);
        self.close_port_forwards(Some(trimmed));
        let removed_child = self
            .tunnels
            .lock()
            .ok()
            .and_then(|mut tunnels| tunnels.remove(trimmed));
        if let Some(child) = removed_child {
            Self::kill_and_reap(child);
        }
        self.close_master(trimmed);
        if let Ok(mut saved) = self.saved_hosts.lock() {
            saved.retain(|h| h.host != trimmed);
            self.persist_saved_hosts(&saved);
        }
        if let Ok(mut live) = self.live_hosts.lock() {
            live.retain(|h| h.host != trimmed);
        }
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.remove(trimmed);
        }
        self.cleanup_unused_connect_lock(trimmed);
        cleanup_unused_control_master_lock(trimmed);
        self.notify_state_change();
    }

    /// Resolves the stable `host_key` for a saved or live SSH host.
    pub fn host_key_for_host(&self, host: &str) -> Option<String> {
        let trimmed = host.trim();
        if let Some(key) = self
            .live_hosts
            .lock()
            .ok()
            .and_then(|g| {
                g.iter()
                    .find(|h| h.host == trimmed)
                    .and_then(|h| h.host_key.clone())
            })
            .filter(|k| !k.is_empty())
        {
            return Some(key);
        }
        self.saved_hosts
            .lock()
            .ok()
            .and_then(|g| {
                g.iter()
                    .find(|h| h.host == trimmed)
                    .and_then(|h| h.host_key.clone())
            })
            .filter(|k| !k.is_empty())
    }

    /// Resolves `(local_port, remote_token, client_id)` for a connected SSH host by `host_key`.
    /// Used by the LAN relay to reverse-proxy paired phone HTTP/WebSocket traffic without
    /// exposing the remote server's secret token to the phone.
    pub fn proxy_target_for_host_key(&self, host_key: &str) -> Option<(u16, String, String)> {
        let key = host_key.trim();
        if key.is_empty() {
            return None;
        }
        self.reconcile_tunnels();
        let host_name = {
            let live = self.live_hosts.lock().ok()?;
            let found = live
                .iter()
                .find(|h| h.host_key.as_deref() == Some(key) && h.local_port.is_some())?;
            found.host.clone()
        };
        let sessions = self.sessions.lock().ok()?;
        let session = sessions.get(&host_name)?;
        Some((
            session.local_port,
            session.token.clone(),
            self.client_id.clone(),
        ))
    }

    /// Resolves the active local loopback port for a forwarded dev-server port on `host_key`.
    pub fn forwarded_port_local_port(&self, host_key: &str, remote_port: u16) -> Option<u16> {
        let key = host_key.trim();
        if key.is_empty() || remote_port == 0 {
            return None;
        }
        let host_name = {
            let live = self.live_hosts.lock().ok()?;
            live.iter()
                .find(|h| h.host_key.as_deref() == Some(key))
                .map(|h| h.host.clone())
        }
        .or_else(|| {
            self.saved_hosts.lock().ok().and_then(|g| {
                g.iter()
                    .find(|h| h.host_key.as_deref() == Some(key))
                    .map(|h| h.host.clone())
            })
        })?;
        let mut forwards = self.port_forwards.lock().ok()?;
        let key_tuple = (host_name, remote_port);
        let alive = match forwards.get_mut(&key_tuple) {
            None => false,
            Some((_, _, Some(child))) => matches!(child.try_wait(), Ok(None)),
            // Held by the master: alive exactly as long as the host's one connection is.
            Some((_, _, None)) => self.master_alive(&key_tuple.0),
        };
        if alive {
            forwards.get(&key_tuple).map(|(port, _, _)| *port)
        } else {
            if let Some((_, _, Some(child))) = forwards.remove(&key_tuple) {
                Self::kill_and_reap(child);
            }
            None
        }
    }

    #[cfg(test)]
    pub(crate) fn insert_test_connected_host(
        &self,
        host: &str,
        host_key: &str,
        local_port: u16,
        token: &str,
    ) {
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.insert(
                host.to_string(),
                Session {
                    token: token.to_string(),
                    local_port,
                    remote_port: local_port,
                },
            );
        }
        self.set_phase(host, host_key, DEFAULT_REMOTE_ROOT, "connected", None);
    }

    pub fn ws_url_for_host(&self, host: &str) -> Option<String> {
        self.reconcile_tunnels();
        let live = self.live_hosts.lock().ok()?;
        let found = live.iter().find(|h| h.host == host.trim())?;
        found.local_port?;
        let sessions = self.sessions.lock().ok()?;
        let session = sessions.get(host.trim())?;
        // The remote server is client-scoped: every socket carries its token and this desktop's id.
        Some(format!(
            "ws://127.0.0.1:{}/?token={}&client={}",
            session.local_port, session.token, self.client_id
        ))
    }

    /// Download URLs for a connected host's workspace files, rebuilt from its own tunnel so the
    /// renderer cannot point the desktop at any other URL. Each item keeps only `cwd`, `path`
    /// and a plain `fileName`.
    pub fn download_requests(
        &self,
        input: &DesktopWorkspaceDownloadInput,
    ) -> Result<Vec<(String, String)>, String> {
        if !Self::is_valid_ssh_target(&input.host) {
            return Err("Unknown SSH host.".to_string());
        }
        let invalid = || "This download request is not valid.".to_string();
        let (port, token) = self
            .sessions
            .lock()
            .ok()
            .and_then(|s| {
                s.get(input.host.trim())
                    .map(|s| (s.local_port, s.token.clone()))
            })
            .filter(|_| self.ws_url_for_host(&input.host).is_some())
            .ok_or_else(invalid)?;
        if input.items.len() > 1000 {
            return Err(invalid());
        }
        input
            .items
            .iter()
            .map(|item| {
                let name = &item.file_name;
                let plain = !name.is_empty()
                    && name.chars().count() <= 255
                    && name.trim() == name
                    && name != "."
                    && name != ".."
                    && !name.contains(['/', '\\', '\0']);
                if item.cwd.is_empty() || item.path.is_empty() || !plain {
                    return Err(invalid());
                }
                let mut url =
                    url::Url::parse(&format!("http://127.0.0.1:{port}/api/workspace/download"))
                        .map_err(|e| e.to_string())?;
                url.query_pairs_mut()
                    .append_pair("cwd", &item.cwd)
                    .append_pair("path", &item.path)
                    .append_pair("token", &token)
                    // A shared remote server scopes the download to this desktop's projects.
                    .append_pair("client", &self.client_id);
                Ok((url.to_string(), name.clone()))
            })
            .collect()
    }

    /// Downloads each file in turn; one failure does not stop the rest. A chosen file is
    /// replaced only once its download finished; in a chosen folder a taken name gets " (1)".
    pub async fn save_downloads(
        requests: Vec<(String, String)>,
        destination: DownloadDestination,
    ) -> DesktopWorkspaceDownloadResult {
        let client = reqwest::Client::builder().no_proxy().build();
        let mut saved = Vec::new();
        let mut failures = Vec::new();
        for (url, file_name) in requests {
            let result = async {
                let client = client.as_ref().map_err(|e| e.to_string())?;
                let mut response = client.get(&url).send().await.map_err(|e| e.to_string())?;
                if !response.status().is_success() {
                    let status = response.status().as_u16();
                    let body: Option<serde_json::Value> = response.json().await.ok();
                    return Err(body
                        .and_then(|b| b.get("error")?.as_str().map(str::to_string))
                        .unwrap_or_else(|| format!("Download failed with status {status}.")));
                }
                let (mut file, final_path, temp) =
                    Self::open_download_target(&destination, &file_name)?;
                let written = async {
                    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
                        std::io::Write::write_all(&mut file, &chunk).map_err(|e| e.to_string())?;
                    }
                    Ok::<_, String>(())
                }
                .await;
                drop(file);
                let written_path = temp.clone().unwrap_or_else(|| final_path.clone());
                if let Err(e) = written.and_then(|_| match &temp {
                    Some(t) => std::fs::rename(t, &final_path).map_err(|e| e.to_string()),
                    None => Ok(()),
                }) {
                    let _ = std::fs::remove_file(&written_path);
                    return Err(e);
                }
                Ok(final_path)
            }
            .await;
            match result {
                Ok(path) => saved.push(DesktopWorkspaceSavedFile {
                    file_name,
                    path: path.to_string_lossy().into_owned(),
                }),
                Err(message) => failures.push(DesktopWorkspaceFailedFile { file_name, message }),
            }
        }
        DesktopWorkspaceDownloadResult {
            canceled: false,
            saved,
            failures,
        }
    }

    /// The open file, its final path, and the temporary path it is renamed from (file target).
    fn open_download_target(
        destination: &DownloadDestination,
        file_name: &str,
    ) -> Result<(std::fs::File, PathBuf, Option<PathBuf>), String> {
        let create = |p: &Path| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(p)
        };
        match destination {
            DownloadDestination::File(path) => {
                let base = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let temp =
                    path.with_file_name(format!(".{base}.{}.download", Uuid::new_v4().simple()));
                let file = create(&temp).map_err(|e| e.to_string())?;
                Ok((file, path.clone(), Some(temp)))
            }
            DownloadDestination::Directory(dir) => {
                let safe_name =
                    sanitize_download_file_name_for_platform(file_name, cfg!(target_os = "windows"));
                let (stem, ext) = match safe_name.rfind('.') {
                    Some(dot) if dot > 0 => (&safe_name[..dot], &safe_name[dot..]),
                    _ => (safe_name.as_str(), ""),
                };
                for index in 0..=999 {
                    let candidate = if index == 0 {
                        safe_name.clone()
                    } else {
                        format!("{stem} ({index}){ext}")
                    };
                    let path = dir.join(&candidate);
                    match create(&path) {
                        Ok(file) => return Ok((file, path, None)),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(e) => return Err(e.to_string()),
                    }
                }
                Err(format!(
                    "Too many files are already named like {file_name}."
                ))
            }
        }
    }

    /// Forwards a connected host's loopback `remote_port` to a free local port and returns its
    /// URL; a live forward of the same (host, port) is reused. Tries IPv4 `127.0.0.1` first and
    /// falls back to IPv6 `[::1]` so dev servers bound only to IPv6 loopback remain reachable.
    pub fn forward_port(&self, host: &str, remote_port: u16) -> Result<String, String> {
        let host = host.trim();
        if !Self::is_valid_ssh_target(host) || remote_port == 0 {
            return Err("This port forward request is not valid.".to_string());
        }
        if self.ws_url_for_host(host).is_none() {
            return Err(format!("{host} is not connected."));
        }
        if let Some(url) = self.live_forward_url(host, remote_port) {
            return Ok(url);
        }
        let entry = self
            .saved_hosts
            .lock()
            .ok()
            .and_then(|g| g.iter().find(|h| h.host == host).cloned())
            .ok_or_else(|| format!("{host} is not a saved SSH host."))?;
        let generation = self.generation(host);
        // ssh listens on the local port once authenticated.
        let accepts = |port| {
            let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
            std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok()
        };

        let mut last_tunnel_error: Option<String> = None;
        for remote_host in REMOTE_LOOPBACK_TARGETS {
            if self.generation(host) != generation {
                return Err(CONNECT_CANCELLED.to_string());
            }
            let local_port = Self::reserve_local_port();
            // Over the host's master when there is one, falling back to a dedicated tunnel if
            // the shared master rejects `-O forward` (e.g. stale control socket).
            let child = if self.master_alive(host) {
                match self.forward_via_master_to(&entry, local_port, remote_host, remote_port, accepts)
                {
                    Ok(()) => None,
                    Err(err) if err == CONNECT_CANCELLED => return Err(err),
                    Err(_) => match self.open_tunnel_to(
                        &entry,
                        local_port,
                        remote_host,
                        remote_port,
                        accepts,
                    ) {
                        Ok(tunnel) => Some(tunnel),
                        Err(err) if err == CONNECT_CANCELLED => return Err(err),
                        Err(err) => {
                            last_tunnel_error = Some(err);
                            continue;
                        }
                    },
                }
            } else {
                match self.open_tunnel_to(&entry, local_port, remote_host, remote_port, accepts) {
                    Ok(tunnel) => Some(tunnel),
                    Err(err) if err == CONNECT_CANCELLED => return Err(err),
                    Err(err) => {
                        last_tunnel_error = Some(err);
                        continue;
                    }
                }
            };
            let discard = |child: Option<SshProcess>| match child {
                Some(child) => Self::kill_and_reap(child),
                None => self.cancel_master_forward_to(&entry, local_port, remote_host, remote_port),
            };
            // ssh accepts on the local port whatever the remote side does; prove the dev server does.
            if !Self::forward_reaches_server(local_port, Duration::from_millis(1500)) {
                discard(child);
                continue;
            }
            // A concurrent request for the same port may have finished first; keep its forward.
            if let Some(url) = self.live_forward_url(host, remote_port) {
                discard(child);
                return Ok(url);
            }
            return self.record_forward(
                &entry,
                remote_port,
                remote_host,
                generation,
                local_port,
                child,
            );
        }

        if let Some(err) = last_tunnel_error {
            return Err(err);
        }
        Err(format!(
            "Nothing on {host} accepts connections on port {remote_port}. Start the server, then try again."
        ))
    }

    /// Keeps a finished forward unless its host was disconnected or renamed since `generation`.
    fn record_forward(
        &self,
        entry: &DesktopRemoteSshSavedHost,
        remote_port: u16,
        remote_host: &'static str,
        generation: u64,
        local_port: u16,
        child: Option<SshProcess>,
    ) -> Result<String, String> {
        let host = entry.host.as_str();
        let discard = |child: Option<SshProcess>| match child {
            Some(child) => Self::kill_and_reap(child),
            None => self.cancel_master_forward_to(entry, local_port, remote_host, remote_port),
        };
        let Ok(mut forwards) = self.port_forwards.lock() else {
            discard(child);
            return Err("The port forward could not be recorded.".to_string());
        };
        // Disconnect and rename bump the generation before closing forwards, so checking it under
        // the lock keeps a forward that finished meanwhile from outliving the host's name.
        if self.generation(host) != generation {
            drop(forwards);
            discard(child);
            return Err(CONNECT_CANCELLED.to_string());
        }
        forwards.insert(
            (host.to_string(), remote_port),
            (local_port, remote_host, child),
        );
        Ok(Self::forward_url(local_port))
    }

    /// Whether a forwarded port reaches a listening server. ssh accepts the local connection
    /// first and closes it once the remote side refuses, so an early EOF or reset means nothing
    /// listens there; a server that stays silent (HTTP waits for the request) or speaks does.
    // ponytail: a refusal slower than `timeout` (very high latency link) still reads as success.
    fn forward_reaches_server(local_port: u16, timeout: Duration) -> bool {
        use std::io::{ErrorKind, Read};
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], local_port));
        let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, timeout) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(timeout));
        match stream.read(&mut [0u8; 1]) {
            Ok(0) => false,
            Ok(_) => true,
            Err(err) => matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
        }
    }

    fn forward_url(local_port: u16) -> String {
        format!("http://127.0.0.1:{local_port}/")
    }

    /// The URL of a still-running forward of (host, remote_port); an exited one is dropped.
    fn live_forward_url(&self, host: &str, remote_port: u16) -> Option<String> {
        let mut forwards = self.port_forwards.lock().ok()?;
        let key = (host.to_string(), remote_port);
        let (local_port, _, child) = forwards.get_mut(&key)?;
        let alive = match child {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            // Held by the master: alive exactly as long as the host's one connection is.
            None => self.master_alive(host),
        };
        if alive {
            return Some(Self::forward_url(*local_port));
        }
        if let Some((_, _, Some(child))) = forwards.remove(&key) {
            Self::kill_and_reap(child);
        }
        None
    }

    /// Closes the port forwards of `host`, or of every host when None.
    fn close_port_forwards(&self, host: Option<&str>) {
        let closed: Vec<(String, u16, u16, &'static str, Option<SshProcess>)> = self
            .port_forwards
            .lock()
            .ok()
            .map(|mut forwards| {
                let keys: Vec<(String, u16)> = forwards
                    .keys()
                    .filter(|(h, _)| host.map_or(true, |host| h == host))
                    .cloned()
                    .collect();
                keys.into_iter()
                    .filter_map(|(h, remote)| {
                        let (local, remote_host, child) = forwards.remove(&(h.clone(), remote))?;
                        Some((h, remote, local, remote_host, child))
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (host, remote_port, local_port, remote_host, child) in closed {
            match child {
                Some(child) => Self::kill_and_reap(child),
                None => {
                    let entry = self
                        .saved_hosts
                        .lock()
                        .ok()
                        .and_then(|g| g.iter().find(|h| h.host == host).cloned());
                    if let Some(entry) = entry {
                        self.cancel_master_forward_to(&entry, local_port, remote_host, remote_port);
                    }
                }
            }
        }
    }

    pub fn kill_all_tunnels(&self) {
        // Cancel any in-flight connect/reconnect threads first so they abort immediately during
        // app quit/update restart instead of spawning new ssh processes after teardown.
        let hosts_to_cancel: Vec<String> = {
            let mut set = BTreeSet::new();
            if let Ok(saved) = self.saved_hosts.lock() {
                for entry in saved.iter() {
                    set.insert(entry.host.clone());
                }
            }
            if let Ok(live) = self.live_hosts.lock() {
                for entry in live.iter() {
                    set.insert(entry.host.clone());
                }
            }
            set.into_iter().collect()
        };
        for host in &hosts_to_cancel {
            self.cancel_connects(host);
            self.passphrases.cancel_for_host(host);
        }
        self.close_port_forwards(None);
        let children: Vec<SshProcess> = self
            .tunnels
            .lock()
            .ok()
            .map(|mut tunnels| tunnels.drain().map(|(_, c)| c).collect())
            .unwrap_or_default();
        for child in children {
            Self::kill_and_reap(child);
        }
        let masters: Vec<SshProcess> = self
            .masters
            .lock()
            .ok()
            .map(|mut masters| masters.drain().map(|(_, c)| c).collect())
            .unwrap_or_default();
        for child in masters {
            Self::kill_and_reap(child);
        }
    }
}

impl Drop for RemoteSshManager {
    fn drop(&mut self) {
        self.kill_all_tunnels();
    }
}

/// Per-host `ensure_control_master` serialization locks so concurrent connects to different
/// hosts never block each other while same-host races never start two masters.
static CONTROL_MASTER_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();

fn control_master_lock_for(host: &str) -> Arc<Mutex<()>> {
    let map = CONTROL_MASTER_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(
        guard
            .entry(host.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

fn cleanup_unused_control_master_lock(host: &str) {
    if let Some(map) = CONTROL_MASTER_LOCKS.get() {
        if let Ok(mut guard) = map.lock() {
            if guard
                .get(host)
                .is_some_and(|lock| Arc::strong_count(lock) == 1)
            {
                guard.remove(host);
            }
        }
    }
}

/// A control socket Saint may delete: inside its own `ssh` state directory, never elsewhere
/// (a user's `~/.ssh` ControlPath belongs to them).
fn is_stale_control_socket_candidate(socket: &std::path::Path, ssh_dir: &std::path::Path) -> bool {
    socket.is_absolute()
        && socket.parent() == Some(ssh_dir)
        && socket
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Removes `path` when it is a socket nothing listens on any more (connecting is refused); a
/// live master's socket accepts and is kept.
fn remove_refusing_socket(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        let is_socket = std::fs::symlink_metadata(path)
            .map(|meta| meta.file_type().is_socket())
            .unwrap_or(false);
        let refused = is_socket
            && matches!(
                std::os::unix::net::UnixStream::connect(path),
                Err(ref e) if e.kind() == std::io::ErrorKind::ConnectionRefused
            );
        refused && std::fs::remove_file(path).is_ok()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// `ControlPath=<socket>` for a literal socket path; `%` is escaped since ssh expands tokens.
fn control_path_option(socket: &Path) -> String {
    format!(
        "ControlPath={}",
        socket.to_string_lossy().replace('%', "%%")
    )
}

/// The `controlpath` line of `ssh -G` output.
fn parse_resolved_control_path(ssh_g_output: &str) -> Option<PathBuf> {
    ssh_g_output
        .lines()
        .find_map(|line| line.trim().strip_prefix("controlpath "))
        .map(str::trim)
        .filter(|path| !path.is_empty() && *path != "none")
        .map(PathBuf::from)
}

/// A port named in ssh's forwarding error that is neither end of the forward Saint asked for:
/// the failed forward came from the user's ssh config, not from Saint.
fn foreign_forward_port(error: &str, local_port: u16, remote_port: u16) -> Option<u16> {
    let leading_port = |rest: &str| -> Option<u16> {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    };
    let mut named = Vec::new();
    for marker in ["listen port ", "listen to port: ", "listen to port "] {
        named.extend(
            error
                .match_indices(marker)
                .filter_map(|(at, _)| leading_port(&error[at + marker.len()..])),
        );
    }
    // "bind [127.0.0.1]:2222: Address already in use"
    named.extend(error.match_indices("bind [").filter_map(|(at, _)| {
        let rest = &error[at..];
        let close = rest.find("]:")?;
        leading_port(&rest[close + 2..])
    }));
    named
        .into_iter()
        .find(|port| *port != local_port && *port != remote_port)
}

#[cfg(test)]
mod live_test;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_concrete_ssh_config_host_aliases() {
        let sample = "
            Host *
              ServerAliveInterval 30
            Host dev-box prod.internal *.wildcard !excluded
              User ubuntu
        ";
        let hosts = RemoteSshManager::parse_ssh_config_hosts(sample);
        assert_eq!(
            hosts,
            vec!["dev-box".to_string(), "prod.internal".to_string()]
        );
    }

    #[test]
    fn validates_ssh_targets_and_normalizes_remote_roots() {
        assert!(RemoteSshManager::is_valid_ssh_target("devbox"));
        assert!(RemoteSshManager::is_valid_ssh_target("ubuntu@10.0.0.5"));
        assert!(RemoteSshManager::is_valid_ssh_target("[::1]"));
        assert!(!RemoteSshManager::is_valid_ssh_target(
            "-oProxyCommand=evil"
        ));
        assert!(!RemoteSshManager::is_valid_ssh_target(
            "ubuntu@-oProxyCommand=evil"
        ));
        assert!(!RemoteSshManager::is_valid_ssh_target("user@host@extra"));
        assert!(!RemoteSshManager::is_valid_ssh_target("@host"));
        assert!(!RemoteSshManager::is_valid_ssh_target("user@"));
        assert!(!RemoteSshManager::is_valid_ssh_target(""));

        assert_eq!(
            RemoteSshManager::normalize_remote_root("~/.saint-remote/"),
            Some(".saint-remote".to_string())
        );
        assert!(RemoteSshManager::normalize_remote_root("../escape").is_none());
        assert!(RemoteSshManager::normalize_remote_root("/abs/path").is_none());
    }

    #[test]
    fn builds_ssh_option_args_and_parses_probe_results() {
        let entry = DesktopRemoteSshSavedHost {
            host: "devbox.internal".to_string(),
            remote_root: Some(".saint-remote".to_string()),
            host_key: Some("a1b2c3d4".to_string()),
            auto_connect: None,
            label: Some("Staging Box".to_string()),
            user: Some("ubuntu".to_string()),
            port: Some(2222),
            identity_file: Some("~/.ssh/id_ed25519".to_string()),
            has_saved_passphrase: None,
        };
        assert_eq!(
            RemoteSshManager::ssh_connection_option_args(&entry),
            vec!["-p", "2222", "-l", "ubuntu", "-i", "~/.ssh/id_ed25519"]
        );

        let running = RemoteSshManager::parse_test_host_output(
            "devbox.internal",
            true,
            "SAINT_SSH_OK\nSAINT_SERVER_RUNNING\n",
            "",
        );
        assert!(running.reachable);
        assert!(running.authenticated);
        assert!(running.server_running);

        let auth_failed = RemoteSshManager::parse_test_host_output(
            "devbox.internal",
            false,
            "",
            "ubuntu@devbox.internal: Permission denied (publickey).",
        );
        assert!(auth_failed.reachable);
        assert!(!auth_failed.authenticated);
        assert!(!auth_failed.server_running);
    }

    #[test]
    fn updates_and_renames_saved_hosts_preserving_host_key() {
        let temp_dir = std::env::temp_dir().join(format!("saint-ssh-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let paths = SaintPaths::from_base_dir(temp_dir.clone());
        let manager = RemoteSshManager::new(paths);

        let state = manager
            .update_host(DesktopRemoteSshUpdateHostInput {
                previous_host: None,
                target: DesktopRemoteSshSavedHost {
                    host: "devbox".to_string(),
                    remote_root: Some("custom/saint".to_string()),
                    host_key: None,
                    auto_connect: None,
                    label: Some("Dev Box".to_string()),
                    user: Some("alice".to_string()),
                    port: Some(2200),
                    identity_file: Some("~/.ssh/dev_key".to_string()),
                    has_saved_passphrase: None,
                },
                passphrase: Some("initial-pass".to_string()),
                clear_passphrase: false,
            })
            .unwrap();
        assert_eq!(state.saved_hosts.len(), 1);
        assert_eq!(state.saved_hosts[0].has_saved_passphrase, Some(true));
        assert_eq!(
            manager.passphrases.get_cached_passphrase("devbox").as_deref(),
            Some("initial-pass")
        );
        let original_key = state.saved_hosts[0].host_key.clone();
        assert!(original_key.is_some());

        let renamed = manager
            .update_host(DesktopRemoteSshUpdateHostInput {
                previous_host: Some("devbox".to_string()),
                target: DesktopRemoteSshSavedHost {
                    host: "devbox-2".to_string(),
                    remote_root: Some("custom/saint".to_string()),
                    host_key: None,
                    auto_connect: None,
                    label: Some("Dev Box 2".to_string()),
                    user: Some("bob".to_string()),
                    port: Some(22),
                    identity_file: Some("~/.ssh/id_ed25519".to_string()),
                    has_saved_passphrase: None,
                },
                passphrase: Some("overwritten-pass".to_string()),
                clear_passphrase: false,
            })
            .unwrap();
        assert_eq!(renamed.saved_hosts.len(), 1);
        assert_eq!(renamed.saved_hosts[0].host, "devbox-2");
        assert_eq!(renamed.saved_hosts[0].host_key, original_key);
        assert_eq!(renamed.saved_hosts[0].label.as_deref(), Some("Dev Box 2"));
        assert_eq!(renamed.saved_hosts[0].user.as_deref(), Some("bob"));
        assert_eq!(renamed.saved_hosts[0].has_saved_passphrase, Some(true));
        assert_eq!(
            manager.passphrases.get_cached_passphrase("devbox-2").as_deref(),
            Some("overwritten-pass")
        );

        let cleared = manager
            .update_host(DesktopRemoteSshUpdateHostInput {
                previous_host: Some("devbox-2".to_string()),
                target: DesktopRemoteSshSavedHost {
                    host: "devbox-2".to_string(),
                    remote_root: Some("custom/saint".to_string()),
                    host_key: None,
                    auto_connect: None,
                    label: Some("Dev Box 2".to_string()),
                    user: Some("bob".to_string()),
                    port: Some(22),
                    identity_file: Some("~/.ssh/id_ed25519".to_string()),
                    has_saved_passphrase: None,
                },
                passphrase: None,
                clear_passphrase: true,
            })
            .unwrap();
        assert_eq!(cleared.saved_hosts[0].has_saved_passphrase, None);
        assert_eq!(manager.passphrases.get_cached_passphrase("devbox-2"), None);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn brackets_first_char_in_remote_root_process_pattern() {
        assert_eq!(
            RemoteSshManager::remote_root_process_pattern(".saint-remote"),
            "[.]saint-remote"
        );
        assert_eq!(
            RemoteSshManager::remote_root_process_pattern("custom/saint"),
            "[c]ustom/saint"
        );
        assert_eq!(RemoteSshManager::remote_root_process_pattern(""), "");
    }

    #[cfg(unix)]
    #[test]
    fn reuses_a_live_port_forward_and_closes_it_on_disconnect() {
        let temp_dir =
            std::env::temp_dir().join(format!("saint-ssh-forward-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let manager = RemoteSshManager::new(SaintPaths::from_base_dir(temp_dir.clone()));
        let sleep = |secs: &str| {
            Command::new("sleep")
                .arg(secs)
                .stdin(Stdio::null())
                .spawn()
                .expect("failed to spawn sleep")
        };
        let mut exited = sleep("0");
        let _ = exited.wait();
        {
            let mut forwards = manager.port_forwards.lock().unwrap();
            forwards.insert(
                ("devbox".to_string(), 5173),
                (41001, "127.0.0.1", Some(sleep("30").into())),
            );
            forwards.insert(
                ("devbox".to_string(), 3000),
                (41002, "[::1]", Some(exited.into())),
            );
            forwards.insert(
                ("other".to_string(), 5173),
                (41003, "127.0.0.1", Some(sleep("30").into())),
            );
            // Held by a master that is not running: as dead as an exited tunnel.
            forwards.insert(("devbox".to_string(), 8080), (41004, "127.0.0.1", None));
        }

        assert_eq!(
            RemoteSshManager::forward_spec_for_host(41001, "127.0.0.1", 5173),
            "127.0.0.1:41001:127.0.0.1:5173"
        );
        assert_eq!(
            RemoteSshManager::forward_spec_for_host(41002, "[::1]", 3000),
            "127.0.0.1:41002:[::1]:3000"
        );

        assert_eq!(
            manager.live_forward_url("devbox", 5173).as_deref(),
            Some("http://127.0.0.1:41001/")
        );
        // An exited forward is dropped so the next request opens a fresh one.
        assert_eq!(manager.live_forward_url("devbox", 3000), None);
        assert!(!manager
            .port_forwards
            .lock()
            .unwrap()
            .contains_key(&("devbox".to_string(), 3000)));
        assert_eq!(manager.live_forward_url("devbox", 8080), None);
        // Only a connected host forwards ports.
        assert!(manager.forward_port("devbox", 5173).is_err());
        assert!(manager.forward_port("-oProxyCommand=x", 5173).is_err());

        manager.disconnect("devbox").unwrap();
        {
            let forwards = manager.port_forwards.lock().unwrap();
            assert!(!forwards.contains_key(&("devbox".to_string(), 5173)));
            assert!(forwards.contains_key(&("other".to_string(), 5173)));
        }
        manager.kill_all_tunnels();
        assert!(manager.port_forwards.lock().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_forward_does_not_outlive_the_connection_that_carried_it() {
        let temp_dir =
            std::env::temp_dir().join(format!("saint-ssh-forward-master-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let manager = RemoteSshManager::new(SaintPaths::from_base_dir(temp_dir.clone()));
        let master = || -> SshProcess {
            Command::new("sleep")
                .arg("30")
                .stdin(Stdio::null())
                .spawn()
                .expect("failed to spawn sleep")
                .into()
        };
        let connect = || manager.masters.lock().unwrap().insert("devbox".to_string(), master());
        connect();
        {
            let mut forwards = manager.port_forwards.lock().unwrap();
            forwards.insert(("devbox".to_string(), 5173), (41001, "127.0.0.1", None));
            // This one has an ssh of its own, which a new shared connection leaves alone.
            forwards.insert(("devbox".to_string(), 3000), (41002, "127.0.0.1", Some(master())));
        }
        assert!(manager.live_forward_url("devbox", 5173).is_some());

        // The connection is replaced, as every reconnect does.
        manager.close_master("devbox");
        connect();
        assert_eq!(manager.live_forward_url("devbox", 5173), None);
        assert!(manager.live_forward_url("devbox", 3000).is_some());

        manager.kill_all_tunnels();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_dropped_host_is_brought_back_whoever_noticed_it_first() {
        let temp_dir =
            std::env::temp_dir().join(format!("saint-ssh-lost-host-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let manager = RemoteSshManager::new(SaintPaths::from_base_dir(temp_dir.clone()));
        manager.set_phase("devbox", "hk-devbox", ".saint", "connected", None);
        let mut exited = Command::new("true").spawn().unwrap();
        exited.wait().unwrap();
        manager.masters.lock().unwrap().insert("devbox".to_string(), exited.into());

        // A window asks for the state before the monitor looks.
        assert_eq!(manager.get_state().hosts[0].phase, "reconnecting");
        assert_eq!(manager.reconcile_tunnels(), vec!["devbox".to_string()]);

        // Not twice while its reconnect runs, and no longer once the user disconnected.
        manager.reconnecting.lock().unwrap().insert("devbox".to_string());
        assert!(manager.reconcile_tunnels().is_empty());
        manager.reconnecting.lock().unwrap().clear();
        manager.disconnect("devbox").unwrap();
        assert!(manager.reconcile_tunnels().is_empty());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn forward_probe_tells_a_listening_server_from_a_refused_channel() {
        use std::net::TcpListener;
        let reaches =
            |port| RemoteSshManager::forward_reaches_server(port, Duration::from_millis(300));
        // Stands in for ssh after the remote refused: accept, then close at once.
        let refused = TcpListener::bind("127.0.0.1:0").unwrap();
        let refused_port = refused.local_addr().unwrap().port();
        let closer = std::thread::spawn(move || drop(refused.accept()));
        assert!(!reaches(refused_port));
        closer.join().unwrap();
        // A dev server holds the connection open, waiting for the request.
        let listening = TcpListener::bind("127.0.0.1:0").unwrap();
        let listening_port = listening.local_addr().unwrap().port();
        let holder = std::thread::spawn(move || {
            let held = listening.accept();
            std::thread::sleep(Duration::from_millis(600));
            drop(held);
        });
        assert!(reaches(listening_port));
        holder.join().unwrap();
        // Nothing listening on the local port at all.
        assert!(!reaches(refused_port));
    }

    #[cfg(unix)]
    #[test]
    fn host_rename_drops_a_port_forward_that_finishes_under_the_old_name() {
        let temp_dir =
            std::env::temp_dir().join(format!("saint-ssh-forward-rename-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let manager = RemoteSshManager::new(SaintPaths::from_base_dir(temp_dir.clone()));
        let sleep = || {
            Command::new("sleep")
                .arg("30")
                .stdin(Stdio::null())
                .spawn()
                .expect("failed to spawn sleep")
        };
        let entry = |host: &str| DesktopRemoteSshSavedHost {
            host: host.to_string(),
            remote_root: None,
            host_key: None,
            auto_connect: None,
            label: None,
            user: None,
            port: None,
            identity_file: None,
            has_saved_passphrase: None,
        };
        // A forward of "devbox" starts before the rename and finishes after it.
        let generation = manager.generation("devbox");
        manager
            .update_host(DesktopRemoteSshUpdateHostInput {
                previous_host: Some("devbox".to_string()),
                target: DesktopRemoteSshSavedHost {
                    host: "devbox-renamed".to_string(),
                    remote_root: None,
                    host_key: None,
                    auto_connect: None,
                    label: None,
                    user: None,
                    port: None,
                    identity_file: None,
                    has_saved_passphrase: None,
                },
                passphrase: None,
                clear_passphrase: false,
            })
            .unwrap();
        assert_eq!(
            manager.record_forward(
                &entry("devbox"),
                5173,
                "127.0.0.1",
                generation,
                41001,
                Some(sleep().into())
            ),
            Err(CONNECT_CANCELLED.to_string())
        );
        assert!(manager.port_forwards.lock().unwrap().is_empty());
        // A forward started after the rename is kept.
        let generation = manager.generation("devbox-renamed");
        assert_eq!(
            manager
                .record_forward(
                    &entry("devbox-renamed"),
                    5173,
                    "127.0.0.1",
                    generation,
                    41002,
                    Some(sleep().into())
                )
                .as_deref(),
            Ok("http://127.0.0.1:41002/")
        );
        manager.kill_all_tunnels();

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn rekeys_tunnel_on_host_rename_so_disconnect_by_new_name_kills_it() {
        let temp_dir =
            std::env::temp_dir().join(format!("saint-ssh-rename-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let paths = SaintPaths::from_base_dir(temp_dir.clone());
        let manager = RemoteSshManager::new(paths);

        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn sleep 30");
        manager
            .tunnels
            .lock()
            .unwrap()
            .insert("devbox".to_string(), child.into());
        manager.insert_test_connected_host("devbox", "a1b2c3d4", 41234, "secret-token");

        manager
            .update_host(DesktopRemoteSshUpdateHostInput {
                previous_host: Some("devbox".to_string()),
                target: DesktopRemoteSshSavedHost {
                    host: "devbox-renamed".to_string(),
                    remote_root: None,
                    host_key: None,
                    auto_connect: None,
                    label: None,
                    user: None,
                    port: None,
                    identity_file: None,
                    has_saved_passphrase: None,
                },
                passphrase: None,
                clear_passphrase: false,
            })
            .unwrap();

        {
            let tunnels = manager.tunnels.lock().unwrap();
            assert!(!tunnels.contains_key("devbox"));
            assert!(tunnels.contains_key("devbox-renamed"));
        }
        assert!(manager.ws_url_for_host("devbox").is_none());
        let ws_url = manager
            .ws_url_for_host("devbox-renamed")
            .expect("ws url should remain available under renamed host");
        assert!(ws_url.starts_with("ws://127.0.0.1:41234/?token=secret-token&client="));

        manager.disconnect("devbox-renamed").unwrap();
        assert!(!manager
            .tunnels
            .lock()
            .unwrap()
            .contains_key("devbox-renamed"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn builds_shell_agnostic_test_host_probe_command() {
        let cmd = RemoteSshManager::test_host_probe_command(".saint-remote");
        assert!(cmd.starts_with("sh -c '"), "cmd: {cmd}");
        assert!(cmd.ends_with('\''), "cmd: {cmd}");
        // Single-quoted outer payload with no inner single quotes is safe in bash, zsh, dash, fish, and csh.
        let inner = &cmd["sh -c '".len()..cmd.len() - 1];
        assert!(!inner.contains('\''), "inner must avoid single quotes: {inner}");
        assert!(inner.contains("SAINT_SSH_OK"));
        assert!(inner.contains("[.]saint-remote"));
    }

    #[test]
    fn set_phase_with_epoch_emits_single_atomic_notification() {
        let temp_dir = std::env::temp_dir().join(format!(
            "saint-remote-ssh-atomic-epoch-{}",
            Uuid::new_v4().simple()
        ));
        let paths = SaintPaths::from_base_dir(temp_dir.clone());
        let manager = RemoteSshManager::new(paths);
        manager.sessions.lock().unwrap().insert(
            "devbox".to_string(),
            Session {
                token: "tok-1".to_string(),
                local_port: 43210,
                remote_port: 3773,
            },
        );
        let mut rx = manager.subscribe_state_changes();

        let state = manager.set_phase_with_epoch(
            "devbox",
            "hk-devbox",
            ".saint",
            "connected",
            None,
            true,
        );
        assert_eq!(state.phase, "connected");
        assert_eq!(state.epoch, 1);
        assert_eq!(state.local_port, Some(43210));
        // Exactly one notification fires — never an intermediate connected(epoch=0) event.
        assert!(rx.try_recv().is_ok());
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn disconnect_inner_without_idle_transition_preserves_phase_without_notifying() {
        let temp_dir = std::env::temp_dir().join(format!(
            "saint-remote-ssh-stop-no-idle-{}",
            Uuid::new_v4().simple()
        ));
        let paths = SaintPaths::from_base_dir(temp_dir.clone());
        let manager = RemoteSshManager::new(paths);
        manager.set_phase("devbox", "hk-devbox", ".saint", "connected", None);
        let mut rx = manager.subscribe_state_changes();

        manager.disconnect_inner("devbox", false).unwrap();
        assert_eq!(
            manager.host_state("devbox").map(|h| h.phase),
            Some("connected".to_string())
        );
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn stale_control_socket_cleanup_only_targets_saint_owned_hash_sockets() {
        #[cfg(windows)]
        let dir = std::path::Path::new(r"C:\Users\u\.saint\userdata\ssh");
        #[cfg(not(windows))]
        let dir = std::path::Path::new("/home/u/.saint/userdata/ssh");
        #[cfg(windows)]
        let outside = std::path::Path::new(r"C:\Users\u\.ssh\cm-cf642c7a");
        #[cfg(not(windows))]
        let outside = std::path::Path::new("/home/u/.ssh/cm-cf642c7a");
        let hash = "cf642c7a2d0c10fe2e7b30c65675799614e9cc6d";
        assert!(is_stale_control_socket_candidate(&dir.join(hash), dir));
        assert!(!is_stale_control_socket_candidate(outside, dir));
        assert!(!is_stale_control_socket_candidate(
            &dir.join("sub").join(hash),
            dir
        ));
        assert!(!is_stale_control_socket_candidate(
            &dir.join("../secrets"),
            dir
        ));
        assert!(!is_stale_control_socket_candidate(
            &dir.join("master.sock"),
            dir
        ));
        assert!(!is_stale_control_socket_candidate(
            std::path::Path::new("relative/cf642c7a"),
            std::path::Path::new("relative")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn stale_control_socket_is_one_that_refuses_connections() {
        let dir = std::env::temp_dir().join(format!("saint-cm-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("abc123");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let client = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        drop(client);
        drop(listener);
        // A test that forks at the wrong moment can hold the listener open a little longer.
        let mut refused = None;
        for _ in 0..100 {
            match std::os::unix::net::UnixStream::connect(&socket) {
                Ok(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
                Err(err) => {
                    refused = Some(err);
                    break;
                }
            }
        }
        let err = refused.expect("the socket kept accepting connections");
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn isolates_default_remote_root_and_tmux_session_per_client_while_sharing_store() {
        let dir_a = std::env::temp_dir().join(format!("saint-client-a-{}", Uuid::new_v4().simple()));
        let dir_b = std::env::temp_dir().join(format!("saint-client-b-{}", Uuid::new_v4().simple()));
        let manager_a = RemoteSshManager::new(SaintPaths::from_base_dir(dir_a.clone()));
        let manager_b = RemoteSshManager::new(SaintPaths::from_base_dir(dir_b.clone()));

        let root_a = manager_a.get_state().default_remote_root;
        let root_b = manager_b.get_state().default_remote_root;
        assert!(root_a.starts_with(&format!("{DEFAULT_REMOTE_ROOT}/clients/")));
        assert!(root_b.starts_with(&format!("{DEFAULT_REMOTE_ROOT}/clients/")));
        assert_ne!(root_a, root_b);
        assert_ne!(
            scripts::tmux_session_name(&root_a),
            scripts::tmux_session_name(&root_b)
        );

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn ssh_base_options_enable_tcp_keepalive_and_tolerant_server_alive_window() {
        assert!(SSH_BASE_OPTIONS.contains(&"TCPKeepAlive=yes"));
        assert!(SSH_BASE_OPTIONS.contains(&"ServerAliveInterval=15"));
        assert!(SSH_BASE_OPTIONS.contains(&"ServerAliveCountMax=6"));
    }

    #[test]
    fn reconnecting_phase_keeps_auto_reconnect_enabled() {
        let temp_dir = std::env::temp_dir().join(format!(
            "saint-remote-ssh-reconnecting-phase-{}",
            Uuid::new_v4().simple()
        ));
        let paths = SaintPaths::from_base_dir(temp_dir.clone());
        let manager = RemoteSshManager::new(paths);
        let state = manager.set_phase("devbox", "hk-devbox", ".saint", "reconnecting", None);
        assert_eq!(state.phase, "reconnecting");
        assert!(!state.auto_reconnect_suppressed);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn per_host_connect_and_control_master_locks_run_concurrently_across_hosts_and_serialize_same_host() {
        use std::sync::Barrier;

        let temp_dir = std::env::temp_dir().join(format!(
            "saint-remote-ssh-per-host-locks-{}",
            Uuid::new_v4().simple()
        ));
        let paths = SaintPaths::from_base_dir(temp_dir.clone());
        let manager = Arc::new(RemoteSshManager::new(paths));

        // 1. Different hosts acquire connect locks and control master locks concurrently
        //    without deadlocking on a barrier held while both locks are locked.
        let barrier = Arc::new(Barrier::new(2));
        let m1 = Arc::clone(&manager);
        let b1 = Arc::clone(&barrier);
        let t1 = std::thread::spawn(move || {
            let connect = m1.connect_lock_for("host-alpha");
            let master = control_master_lock_for("host-alpha");
            let _c_guard = connect.lock().unwrap();
            let _m_guard = master.lock().unwrap();
            b1.wait();
        });
        let m2 = Arc::clone(&manager);
        let b2 = Arc::clone(&barrier);
        let t2 = std::thread::spawn(move || {
            let connect = m2.connect_lock_for("host-beta");
            let master = control_master_lock_for("host-beta");
            let _c_guard = connect.lock().unwrap();
            let _m_guard = master.lock().unwrap();
            b2.wait();
        });
        t1.join().unwrap();
        t2.join().unwrap();

        // 2. Same host serializes cleanly: second acquirer observes try_lock failure while held.
        let same_a = manager.connect_lock_for("host-alpha");
        let same_b = manager.connect_lock_for("host-alpha");
        let guard = same_a.lock().unwrap();
        assert!(same_b.try_lock().is_err(), "same-host connect lock must serialize");
        drop(guard);
        assert!(same_b.try_lock().is_ok());

        let cm_a = control_master_lock_for("host-alpha");
        let cm_b = control_master_lock_for("host-alpha");
        let cm_guard = cm_a.lock().unwrap();
        assert!(cm_b.try_lock().is_err(), "same-host control master lock must serialize");
        drop(cm_guard);
        drop(cm_a);
        drop(cm_b);
        drop(same_a);
        drop(same_b);

        // 3. forget_host cleans up unused lock map entries; update_host cleans up old name on rename.
        manager.forget_host("host-alpha");
        assert!(!manager.connect_locks.lock().unwrap().contains_key("host-alpha"));

        let _ = manager.connect_lock_for("host-beta");
        manager
            .update_host(DesktopRemoteSshUpdateHostInput {
                previous_host: Some("host-beta".to_string()),
                target: DesktopRemoteSshSavedHost {
                    host: "host-gamma".to_string(),
                    remote_root: None,
                    host_key: None,
                    auto_connect: None,
                    label: None,
                    user: None,
                    port: None,
                    identity_file: None,
                    has_saved_passphrase: None,
                },
                passphrase: None,
                clear_passphrase: false,
            })
            .unwrap();
        assert!(!manager.connect_locks.lock().unwrap().contains_key("host-beta"));

        cleanup_unused_control_master_lock("host-gamma");
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    fn entry_with_connection_options() -> DesktopRemoteSshSavedHost {
        DesktopRemoteSshSavedHost {
            host: "devbox".to_string(),
            remote_root: None,
            host_key: None,
            auto_connect: None,
            label: None,
            user: Some("alice".to_string()),
            port: Some(2200),
            identity_file: Some("~/.ssh/id_devbox".to_string()),
            has_saved_passphrase: None,
        }
    }

    #[test]
    fn control_requests_skip_the_user_ssh_config_and_name_the_literal_socket() {
        let socket =
            Path::new("/home/u/.saint/userdata/ssh/cf642c7a2d0c10fe2e7b30c65675799614e9cc6d");
        for extra in [
            &["-O", "check"][..],
            &["-O", "exit"][..],
            &["-O", "forward", "-L", "127.0.0.1:41001:127.0.0.1:3773"][..],
            &["-O", "cancel", "-L", "127.0.0.1:41001:127.0.0.1:3773"][..],
        ] {
            let args = RemoteSshManager::control_request_args(socket, "devbox", extra);
            assert_eq!(&args[..2], ["-F", "/dev/null"]);
            assert!(args.contains(&"BatchMode=yes".to_string()));
            assert!(args.contains(&format!("ControlPath={}", socket.display())));
            assert!(args.windows(extra.len()).any(|w| w == extra));
            assert_eq!(&args[args.len() - 2..], ["--", "devbox"]);
            assert!(!args.iter().any(|a| a.contains("%C")));
            assert!(!args
                .iter()
                .any(|a| ["-p", "-l", "-i"].contains(&a.as_str())));
        }
        // ssh expands tokens in ControlPath, so a literal `%` must stay literal.
        let args = RemoteSshManager::control_request_args(
            Path::new("/tmp/a%b/ff"),
            "devbox",
            &["-O", "check"],
        );
        assert!(args.contains(&"ControlPath=/tmp/a%%b/ff".to_string()));
    }

    #[test]
    fn masters_clear_config_forwards_and_listen_on_the_literal_socket() {
        let entry = entry_with_connection_options();
        let socket = Path::new("/home/u/.saint/userdata/ssh/0123abcd");
        let args = RemoteSshManager::master_args(&entry, socket);
        let has_option = |value: &str| args.windows(2).any(|w| w[0] == "-o" && w[1] == value);
        assert!(has_option("ClearAllForwardings=yes"));
        assert!(has_option(
            "ControlPath=/home/u/.saint/userdata/ssh/0123abcd"
        ));
        assert!(has_option("ControlMaster=yes"));
                assert!(has_option("ControlPersist=no"));
        assert!(has_option("Compression=yes"));
        assert!(has_option("BatchMode=yes"));
        assert!(args.contains(&"-N".to_string()));
        assert!(!args.iter().any(|a| a == "-L" || a.contains("%C")));
        // The master connects as the saved host says; only `-O` requests drop these.
        assert!(args.windows(2).any(|w| w == ["-p", "2200"]));
        assert!(args.windows(2).any(|w| w == ["-l", "alice"]));
        assert!(args.windows(2).any(|w| w == ["-i", "~/.ssh/id_devbox"]));
        assert_eq!(&args[args.len() - 2..], ["--", "devbox"]);
    }

    #[test]
    fn plain_tunnels_survive_a_failed_config_forward() {
        let entry = entry_with_connection_options();
        let args = RemoteSshManager::plain_tunnel_args_to(&entry, 41001, "127.0.0.1", 3773);
        let has_option = |value: &str| args.windows(2).any(|w| w[0] == "-o" && w[1] == value);
        assert!(has_option("ExitOnForwardFailure=no"));
        assert!(has_option("ControlPath=none"));
        assert!(has_option("ControlMaster=no"));
        // ClearAllForwardings would drop the tunnel's own -L as well.
        assert!(!has_option("ClearAllForwardings=yes"));
        assert!(args
            .windows(2)
            .any(|w| w == ["-L", "127.0.0.1:41001:127.0.0.1:3773"]));
        assert_eq!(&args[args.len() - 2..], ["--", "devbox"]);

        let ipv6_args = RemoteSshManager::plain_tunnel_args_to(&entry, 41002, "[::1]", 5173);
        assert!(ipv6_args
            .windows(2)
            .any(|w| w == ["-L", "127.0.0.1:41002:[::1]:5173"]));
    }

    #[test]
    fn parses_the_resolved_control_path_from_ssh_g_output() {
        let output = "user alice\nhostname 10.0.0.2\ncontrolpath /home/u/.saint/userdata/ssh/cf64\nport 22\n";
        assert_eq!(
            parse_resolved_control_path(output),
            Some(PathBuf::from("/home/u/.saint/userdata/ssh/cf64"))
        );
        assert_eq!(parse_resolved_control_path("controlpath none\n"), None);
        assert_eq!(parse_resolved_control_path("user alice\n"), None);
    }

    #[test]
    fn tells_a_config_forward_conflict_from_saints_own_forward_failure() {
        let remote = "mux_client_forward: forwarding request failed: remote port forwarding failed for listen port 2222";
        assert_eq!(foreign_forward_port(remote, 41001, 3773), Some(2222));
        let bind = "bind [127.0.0.1]:8080: Address already in use\nchannel_setup_fwd_listener_tcpip: cannot listen to port: 8080";
        assert_eq!(foreign_forward_port(bind, 41001, 3773), Some(8080));
        // Saint's own ports, or no port at all, are not a config conflict.
        let own = "bind [127.0.0.1]:41001: Address already in use\ncannot listen to port: 41001";
        assert_eq!(foreign_forward_port(own, 41001, 3773), None);
        assert_eq!(
            foreign_forward_port(
                "mux_client_forward: forwarding request failed: Port forwarding failed",
                41001,
                3773
            ),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn ending_a_private_tunnel_master_removes_its_socket_but_not_a_shared_one() {
        let dir = std::env::temp_dir().join(format!("saint-pm-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let spawn = || {
            Command::new("sleep")
                .arg("30")
                .stdin(Stdio::null())
                .spawn()
                .expect("failed to spawn sleep")
        };
        let private_socket = dir.join("aa11");
        let shared_socket = dir.join("bb22");
        let _private_listener = std::os::unix::net::UnixListener::bind(&private_socket).unwrap();
        let _shared_listener = std::os::unix::net::UnixListener::bind(&shared_socket).unwrap();
        let mut private = SshProcess {
            child: spawn(),
            control_path: Some(private_socket.clone()),
            owns_control_path: true,
        };
        let shared = SshProcess {
            child: spawn(),
            control_path: Some(shared_socket.clone()),
            owns_control_path: false,
        };
        assert!(private.is_running());
        RemoteSshManager::kill_and_reap(private);
        RemoteSshManager::kill_and_reap(shared);
        assert!(!private_socket.exists());
        assert!(shared_socket.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn sweeps_only_dead_private_tunnel_sockets() {
        let dir = std::env::temp_dir().join(format!("saint-sw-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let bind = |name: String| {
            let path = dir.join(name);
            (std::os::unix::net::UnixListener::bind(&path).unwrap(), path)
        };
        let (dead_private, dead_private_path) = bind(Uuid::new_v4().simple().to_string());
        drop(dead_private);
        let (_live_private, live_private_path) = bind(Uuid::new_v4().simple().to_string());
        // A dead shared-master socket is left to that host's own `remove_stale_control_socket`.
        let (dead_shared, dead_shared_path) = bind("c".repeat(40));
        drop(dead_shared);
        RemoteSshManager::remove_stale_private_sockets(&dir);
        assert!(!dead_private_path.exists());
        assert!(live_private_path.exists());
        assert!(dead_shared_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_ssh_config_tabs_equals_and_recursive_includes() {
        let hosts = RemoteSshManager::parse_ssh_config_hosts(
            "Host\ttab-box\nHost=eq-box\nHost = spaced-eq-box another-box\nHost *.wild !excluded\n",
        );
        assert_eq!(hosts, vec!["another-box", "eq-box", "spaced-eq-box", "tab-box"]);

        let tmp = std::env::temp_dir().join(format!("saint-sshcfg-{}", Uuid::new_v4().simple()));
        let ssh_dir = tmp.join(".ssh");
        let conf_d = ssh_dir.join("config.d");
        std::fs::create_dir_all(&conf_d).unwrap();
        std::fs::write(
            ssh_dir.join("config"),
            "Include config.d/*.conf\nInclude ~/.ssh/extra_config\nHost main-box\n",
        )
        .unwrap();
        // Include a self-cycle to verify cycle protection terminates cleanly.
        std::fs::write(
            conf_d.join("work.conf"),
            "Include ~/.ssh/config\nHost\twork-mac\n",
        )
        .unwrap();
        std::fs::write(ssh_dir.join("extra_config"), "Host=orbstack-vm\n").unwrap();

        let mut discovered = BTreeSet::new();
        let mut visited = BTreeSet::new();
        RemoteSshManager::collect_ssh_config_hosts_from_file(
            &ssh_dir.join("config"),
            &tmp,
            &ssh_dir,
            0,
            &mut visited,
            &mut discovered,
        );
        assert_eq!(
            discovered.into_iter().collect::<Vec<_>>(),
            vec!["main-box", "orbstack-vm", "work-mac"]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sanitizes_download_file_names_for_windows_ntfs() {
        assert_eq!(
            sanitize_download_file_name_for_platform("2026-01-01T12:00:00.log", true),
            "2026-01-01T12_00_00.log"
        );
        assert_eq!(
            sanitize_download_file_name_for_platform("report?.pdf.", true),
            "report_.pdf"
        );
        assert_eq!(
            sanitize_download_file_name_for_platform("CON.txt", true),
            "_CON.txt"
        );
        assert_eq!(sanitize_download_file_name_for_platform("nul", true), "_nul");
        // POSIX keeps colons and question marks intact.
        assert_eq!(
            sanitize_download_file_name_for_platform("2026-01-01T12:00:00.log", false),
            "2026-01-01T12:00:00.log"
        );
    }

    #[test]
    fn classifies_windows_remote_host_without_posix_shell() {
        let result = RemoteSshManager::parse_test_host_output(
            "winbox",
            false,
            "",
            "'sh' is not recognized as an internal or external command,\r\noperable program or batch file.\r\n",
        );
        assert!(result.reachable);
        assert!(result.authenticated);
        assert!(!result.server_running);
        assert!(result.message.contains("Windows SSH host"));
    }

    #[cfg(unix)]
    #[test]
    fn control_dir_falls_back_to_tmp_when_state_dir_is_too_long() {
        let base = std::env::temp_dir().join(format!(
            "saint-very-long-home-dir-{}-{}",
            "x".repeat(60),
            Uuid::new_v4().simple()
        ));
        let paths = SaintPaths::from_base_dir(base.clone());
        let mgr = RemoteSshManager::new(paths);
        let control = mgr.control_dir().expect("expected /tmp fallback control dir");
        assert!(control.to_string_lossy().starts_with("/tmp/saint-ssh-"));
        assert!(control.to_string_lossy().len() + 1 + 40 <= MAX_CONTROL_PATH_LENGTH);
        let entry: DesktopRemoteSshSavedHost =
            serde_json::from_value(serde_json::json!({"host":"saint-example-host"})).unwrap();
        let socket = mgr.resolve_control_path(&entry).expect("a shared socket");
        assert_eq!(socket.parent(), Some(control.as_path()));
        let _ = std::fs::remove_dir_all(&base);
    }

    fn probe_server(
        version: &str,
        reachable: Option<bool>,
        compatible: Option<bool>,
        action: Option<&str>,
        message: Option<&str>,
    ) -> scripts::ProbeServer {
        scripts::ProbeServer {
            port: 39677,
            version: version.to_string(),
            token: "tok-live".to_string(),
            reachable,
            compatible,
            busy: false,
            compatibility_action: action.map(str::to_string),
            compatibility_message: message.map(str::to_string),
        }
    }

    #[test]
    fn decide_running_server_reuses_any_compatible_version_to_prevent_tug_of_war() {
        // 1.3.9 connecting/reconnecting to a compatible running 1.3.8 server must reuse it.
        let older_compat = probe_server("1.3.8-82a066dffbe4", Some(true), Some(true), None, None);
        for allow_upgrade in [false, true] {
            assert_eq!(
                decide_running_server(
                    "ac-ubuntu-7",
                    Some(&older_compat),
                    "1.3.9-a71451ad3b8d",
                    allow_upgrade,
                ),
                RunningServerDecision::Reuse {
                    port: 39677,
                    token: "tok-live".into(),
                    version: "1.3.8-82a066dffbe4".into(),
                    reason: "compatible older version",
                }
            );
        }

        // 1.3.8 connecting/reconnecting to a compatible running 1.3.9 server must reuse it.
        let newer_compat = probe_server("1.3.9-a71451ad3b8d", Some(true), Some(true), None, None);
        for allow_upgrade in [false, true] {
            assert_eq!(
                decide_running_server(
                    "ac-ubuntu-7",
                    Some(&newer_compat),
                    "1.3.8-82a066dffbe4",
                    allow_upgrade,
                ),
                RunningServerDecision::Reuse {
                    port: 39677,
                    token: "tok-live".into(),
                    version: "1.3.9-a71451ad3b8d".into(),
                    reason: "compatible newer version",
                }
            );
        }

        // Same version with different build hash is reused.
        let same_ver_diff_hash =
            probe_server("1.3.9-111111111111", Some(true), Some(true), None, None);
        assert_eq!(
            decide_running_server(
                "ac-ubuntu-7",
                Some(&same_ver_diff_hash),
                "1.3.9-222222222222",
                false,
            ),
            RunningServerDecision::Reuse {
                port: 39677,
                token: "tok-live".into(),
                version: "1.3.9-111111111111".into(),
                reason: "same version",
            }
        );
    }

    #[test]
    fn decide_running_server_never_blocks_remote_host_across_versions() {
        // Incompatible server (newer or older) starts a compatible server in this client's isolated home instead of refusing.
        let newer_incompat = probe_server(
            "1.4.0-abcdef012345",
            Some(true),
            Some(false),
            Some("update-client"),
            Some("Protocol epoch mismatch"),
        );
        for allow_upgrade in [false, true] {
            assert_eq!(
                decide_running_server(
                    "ac-ubuntu-7",
                    Some(&newer_incompat),
                    "1.3.9-a71451ad3b8d",
                    allow_upgrade,
                ),
                RunningServerDecision::StartMine
            );
        }

        let older_incompat = probe_server(
            "1.2.0-0123456789ab",
            Some(true),
            Some(false),
            Some("update-server"),
            Some("Missing capability"),
        );
        for allow_upgrade in [false, true] {
            assert_eq!(
                decide_running_server(
                    "ac-ubuntu-7",
                    Some(&older_incompat),
                    "1.3.9-a71451ad3b8d",
                    allow_upgrade,
                ),
                RunningServerDecision::StartMine
            );
        }

        // Unreachable/hung server is restarted regardless of version.
        let hung = probe_server("1.4.0-abcdef012345", Some(false), None, None, None);
        assert_eq!(
            decide_running_server("ac-ubuntu-7", Some(&hung), "1.3.9-a71451ad3b8d", false),
            RunningServerDecision::StartMine
        );

        // Fallback when `/ws/negotiate` is unavailable (compatible == None):
        // equal or newer version reuses without blocking; older version upgrades cleanly.
        let legacy_newer = probe_server("1.4.0-abcdef012345", Some(true), None, None, None);
        assert!(matches!(
            decide_running_server("ac-ubuntu-7", Some(&legacy_newer), "1.3.9-a71451ad3b8d", true),
            RunningServerDecision::Reuse { .. }
        ));
        let legacy_same = probe_server("1.3.9-111111111111", Some(true), None, None, None);
        assert!(matches!(
            decide_running_server("ac-ubuntu-7", Some(&legacy_same), "1.3.9-222222222222", false),
            RunningServerDecision::Reuse { .. }
        ));
        let legacy_older = probe_server("1.2.10-111111111111", Some(true), None, None, None);
        assert_eq!(
            decide_running_server("ac-ubuntu-7", Some(&legacy_older), "1.3.9-222222222222", false),
            RunningServerDecision::StartMine
        );
        assert_eq!(
            decide_running_server("ac-ubuntu-7", Some(&legacy_older), "1.3.9-222222222222", true),
            RunningServerDecision::StartMine
        );

        // Per-client isolated root auto-upgrades an older running server (e.g. 1.6.1 -> 1.6.2)
        // even when `/ws/negotiate` reports compatible=true, because no other client shares it.
        let older_compat_rust = probe_server("1.6.1", Some(true), Some(true), None, None);
        assert_eq!(
            decide_running_server_for_root(
                "ac-ubuntu-7",
                Some(&older_compat_rust),
                "1.6.2",
                true,
                ".saint-remote/clients/dev-client-1",
            ),
            RunningServerDecision::StartMine
        );

        // Not while something runs on it, unless this desktop cannot talk to it at all.
        let decide = |compatible| {
            let busy = scripts::ProbeServer {
                busy: true,
                ..probe_server("1.6.1", Some(true), compatible, None, None)
            };
            let root = ".saint-remote/clients/dev-client-1";
            decide_running_server_for_root("ac-ubuntu-7", Some(&busy), "1.6.2", true, root)
        };
        assert!(matches!(decide(Some(true)), RunningServerDecision::Reuse { .. }));
        assert_eq!(decide(Some(false)), RunningServerDecision::StartMine);
    }

    #[test]
    fn kill_all_tunnels_cancels_inflight_connect_generations() {
        let dir = std::env::temp_dir().join(format!("saint-kill-all-test-{}", Uuid::new_v4()));
        let paths = SaintPaths::from_base_dir(dir.clone());
        let manager = RemoteSshManager::new(paths);
        manager.set_phase("devbox", "hk-devbox", ".saint-remote", "checking", None);

        let before = manager.generation("devbox");
        manager.kill_all_tunnels();
        let after = manager.generation("devbox");

        assert_eq!(after, before + 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn dropping_non_owning_ssh_process_removes_dead_control_socket() {
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("saint-ssh-drop-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let socket_path = dir.join("cm-dead.sock");
        {
            let _listener = UnixListener::bind(&socket_path).expect("bind");
        }
        assert!(socket_path.exists());

        let child = Command::new("true").spawn().expect("spawn true");
        let proc = SshProcess {
            child,
            control_path: Some(socket_path.clone()),
            owns_control_path: false,
        };
        drop(proc);

        assert!(
            !socket_path.exists(),
            "dead control socket should be removed on SshProcess drop"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
