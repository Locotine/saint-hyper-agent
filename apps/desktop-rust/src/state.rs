// FILE: state.rs
// Purpose: Resolves `~/.saint` (`SAINT_HOME`) paths and holds shared Rust Desktop state.
// Layer: Desktop core state (Stable-only per migration specification).

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::oneshot;

use crate::appsnap::AppSnapHost;
use crate::backend::BackendSupervisor;
use crate::browser::BrowserManager;
use crate::cua_host::CuaDriverHost;
use crate::fast_tools_host::FastToolsHostManager;
use crate::lan_relay::LanRelayManager;
use crate::pty_host::PtyHostManager;
use crate::remote_ssh::RemoteSshManager;
use crate::updater::UpdaterCoordinator;
use crate::window_state::{DesktopMenuAccelerators, DesktopWindowState, WindowStatePersister};

pub const APP_DISPLAY_NAME: &str = "Saint Hyper Agent";
pub const APP_BUNDLE_ID: &str = "com.locotine.saint";
pub const DEFAULT_HOME_DIR_NAME: &str = ".saint";

#[derive(Debug, Clone)]
pub struct SaintPaths {
    pub base_dir: PathBuf,
    pub is_isolated_dev_instance: bool,
    pub state_dir: PathBuf,
    pub log_dir: PathBuf,
    pub window_state_path: PathBuf,
    pub custom_title_bar_path: PathBuf,
    pub agent_cursor_preference_path: PathBuf,
    pub storage_snapshot_path: PathBuf,
    pub remote_ssh_hosts_path: PathBuf,
    pub lan_relay_state_path: PathBuf,
    pub appsnap_captures_dir: PathBuf,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn tasklist_csv_contains_pid(text: &str, pid: u32) -> bool {
    let target = pid.to_string();
    text.lines().any(|line| {
        line.split(',')
            .nth(1)
            .map(|field| field.trim().trim_matches('"') == target)
            .unwrap_or(false)
    })
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // tasklist outputs OEM codepage bytes on non-English Windows; CSV format keeps
        // the PID in column 2 across every locale without substring false positives.
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .creation_flags(0x0800_0000)
            .output()
            .ok()
            .map(|out| tasklist_csv_contains_pid(&String::from_utf8_lossy(&out.stdout), pid))
            .unwrap_or(false)
    }

    #[cfg(unix)]
    {
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if raw_pid <= 0 {
            return false;
        }
        // SAFETY: kill(pid, 0) checks process existence without delivering a signal.
        if unsafe { libc::kill(raw_pid, 0) } == 0 {
            true
        } else {
            std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
    }

    #[cfg(not(any(target_os = "windows", unix)))]
    {
        false
    }
}

fn is_saint_home_locked_by_live_process(base_dir: &Path) -> bool {
    let sub_dir = if cfg!(debug_assertions) {
        "dev"
    } else {
        "userdata"
    };
    let owner_path = base_dir
        .join(sub_dir)
        .join("state.sqlite.lifecycle-lock")
        .join("owner.json");
    let Ok(raw) = std::fs::read_to_string(owner_path) else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    let Some(pid) = parsed.get("pid").and_then(|v| v.as_u64()) else {
        return false;
    };
    let pid_u32 = pid as u32;
    pid_u32 != std::process::id() && is_pid_alive(pid_u32)
}

fn seed_dev_state_from_userdata(base_dir: &Path) {
    let src_userdata = base_dir.join("userdata");
    let dst_dev = base_dir.join("dev");
    let _ = std::fs::create_dir_all(&dst_dev);
    for file_name in ["settings.json", "keybindings.json"] {
        let src = src_userdata.join(file_name);
        let dst = dst_dev.join(file_name);
        if src.is_file() && !dst.exists() {
            let _ = std::fs::copy(&src, &dst);
        }
    }
}

fn seed_isolated_dev_userdata(source_base: &Path, target_base: &Path) {
    let src_userdata = source_base.join("userdata");
    for sub in ["userdata", "dev"] {
        let dst_dir = target_base.join(sub);
        let _ = std::fs::create_dir_all(&dst_dir);
        for file_name in [
            "settings.json",
            "keybindings.json",
            "desktop-custom-title-bar.json",
            "agent-cursor-colors.json",
            "remote-ssh-hosts.json",
        ] {
            let src = src_userdata.join(file_name);
            let dst = dst_dir.join(file_name);
            if src.is_file() && !dst.exists() {
                let _ = std::fs::copy(&src, &dst);
            }
        }
    }
}

impl SaintPaths {
    /// `~/.saint`, the home used when `SAINT_HOME` is not set.
    pub fn default_base_dir() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(DEFAULT_HOME_DIR_NAME)
    }

    /// Resolves `~/.saint` (or `SAINT_HOME` when set), preserving 100% compatibility
    /// with existing Electron user data, SQLite databases, and window state files.
    /// In debug builds only, if another Saint instance holds the SQLite lifecycle lock on
    /// `~/.saint`, isolates into `~/.saint-rust-dev` so side-by-side testing works cleanly.
    pub fn resolve() -> Self {
        let explicit_home = std::env::var("SAINT_HOME")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);

        let default_home = Self::default_base_dir();

        let primary_dir = explicit_home.clone().unwrap_or_else(|| default_home.clone());

        if cfg!(debug_assertions) {
            seed_dev_state_from_userdata(&primary_dir);
        }

        // Dev-only: a release build must never silently move a user to another
        // home (and an empty database) because some process holds the lock.
        if cfg!(debug_assertions)
            && explicit_home.is_none()
            && is_saint_home_locked_by_live_process(&primary_dir)
        {
            let isolated_dir = dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".saint-rust-dev");
            seed_isolated_dev_userdata(&primary_dir, &isolated_dir);
            let mut paths = Self::from_base_dir(isolated_dir);
            paths.is_isolated_dev_instance = true;
            return paths;
        }

        Self::from_base_dir(primary_dir)
    }

    pub fn from_base_dir(base_dir: PathBuf) -> Self {
        let state_dir = base_dir.join("userdata");
        let log_dir = state_dir.join("logs");
        let window_state_path = state_dir.join("desktop-window-state.json");
        let custom_title_bar_path = state_dir.join("desktop-custom-title-bar.json");
        let agent_cursor_preference_path = state_dir.join("agent-cursor-colors.json");
        let storage_snapshot_path = state_dir.join("saint-storage-origin-v1.json");
        let remote_ssh_hosts_path = state_dir.join("remote-ssh-hosts.json");
        let lan_relay_state_path = state_dir.join("lan-relay-state.json");
        let appsnap_captures_dir = state_dir.join("appsnap-captures");

        Self {
            base_dir,
            is_isolated_dev_instance: false,
            state_dir,
            log_dir,
            window_state_path,
            custom_title_bar_path,
            agent_cursor_preference_path,
            storage_snapshot_path,
            remote_ssh_hosts_path,
            lan_relay_state_path,
            appsnap_captures_dir,
        }
    }

    pub fn ensure_directories(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.state_dir)?;
        std::fs::create_dir_all(&self.log_dir)?;
        std::fs::create_dir_all(&self.appsnap_captures_dir)?;
        Ok(())
    }
}

pub struct DesktopSharedState {
    pub paths: SaintPaths,
    pub ws_url: RwLock<Option<String>>,
    pub custom_title_bar_active: bool,
    pub menu_accelerators: RwLock<DesktopMenuAccelerators>,
    pub last_emitted_window_state: Mutex<Option<DesktopWindowState>>,
    pub window_state_persister: WindowStatePersister,
    pub active_context_menu: Mutex<Option<(String, oneshot::Sender<Option<String>>)>>,
    pub quit_allowed: AtomicBool,
    pub pending_quit_request_id: Mutex<Option<String>>,
    /// Tracks whether the renderer has acknowledged a pending quit request with `Ready`.
    /// Cleared immediately on valid `Ready` (even when `running_count > 0`) so the 3s
    /// unresponsive-renderer failsafe never force-closes while the confirmation dialog is open.
    pub awaiting_quit_ready_id: Mutex<Option<String>>,
    pub backend: Arc<BackendSupervisor>,
    pub pty_host: Arc<PtyHostManager>,
    pub fast_tools_host: Arc<FastToolsHostManager>,
    pub browser: Arc<BrowserManager>,
    pub cua_host: Arc<CuaDriverHost>,
    pub appsnap: Arc<AppSnapHost>,
    pub remote_ssh: Arc<RemoteSshManager>,
    pub lan_relay: Arc<LanRelayManager>,
    pub updater: Arc<UpdaterCoordinator>,
}

impl DesktopSharedState {
    pub fn new(paths: SaintPaths, custom_title_bar_active: bool) -> Arc<Self> {
        let browser = Arc::new(BrowserManager::new());
        let cua_host = Arc::new(CuaDriverHost::new(paths.clone()));
        let appsnap = Arc::new(AppSnapHost::new(paths.clone()));
        let remote_ssh = Arc::new(RemoteSshManager::new(paths.clone()));
        remote_ssh.start_monitor();
        // Note: `remote_ssh.auto_connect_saved_hosts()` is kicked off in `lib.rs` right after
        // the `desktop:remote-ssh-state` event subscriber is attached so startup phase transitions
        // and passphrase prompts are never missed by the webview.
        let pty_host = Arc::new(PtyHostManager::new());
        let fast_tools_host = Arc::new(FastToolsHostManager::start());
        let updater = Arc::new(UpdaterCoordinator::new());
        let backend = Arc::new(BackendSupervisor::new(paths.clone()));
        let lan_relay = Arc::new(LanRelayManager::new(
            paths.lan_relay_state_path.clone(),
            Arc::clone(&backend),
            Arc::clone(&remote_ssh),
        ));

        let initial_ws_url = std::env::var("SAINT_DESKTOP_WS_URL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| backend.current_ws_url().to_string());

        let window_state_persister = WindowStatePersister::new(paths.window_state_path.clone());

        Arc::new(Self {
            paths,
            ws_url: RwLock::new(Some(initial_ws_url)),
            custom_title_bar_active,
            menu_accelerators: RwLock::new(DesktopMenuAccelerators::default()),
            last_emitted_window_state: Mutex::new(None),
            window_state_persister,
            active_context_menu: Mutex::new(None),
            quit_allowed: AtomicBool::new(false),
            pending_quit_request_id: Mutex::new(None),
            awaiting_quit_ready_id: Mutex::new(None),
            backend,
            pty_host,
            fast_tools_host,
            browser,
            cua_host,
            appsnap,
            remote_ssh,
            lan_relay,
            updater,
        })
    }

    pub fn current_ws_url(&self) -> Option<String> {
        self.ws_url.read().ok().and_then(|g| g.clone())
    }

    pub fn set_ws_url(&self, next: Option<String>) {
        if let Ok(mut guard) = self.ws_url.write() {
            *guard = next;
        }
    }

}

pub fn is_trusted_external_url(raw: &str) -> bool {
    match url::Url::parse(raw.trim()) {
        Ok(parsed) => matches!(parsed.scheme(), "http" | "https" | "mailto"),
        Err(_) => false,
    }
}

/// Explorer reads its own command line: it needs quotes after the comma, not around the whole
/// argument, and opens the default folder for a path with forward slashes.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn explorer_select_arg(target: &str) -> String {
    format!("/select,\"{}\"", target.replace('/', "\\"))
}

pub fn reveal_path_in_file_manager(target: &Path) -> Result<(), String> {
    if target.as_os_str().is_empty() {
        return Err("Target path is empty".to_string());
    }
    if !target.exists() {
        return Err(format!("Path does not exist: {}", target.display()));
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("explorer.exe")
            .raw_arg(explorer_select_arg(&target.to_string_lossy()))
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(target)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        let open_target = if target.is_dir() {
            target
        } else {
            target.parent().unwrap_or(target)
        };
        let mut cmd = std::process::Command::new("xdg-open");
        crate::clear_injected_linux_webkit_env(&mut cmd);
        cmd.arg(open_target).spawn().map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_select_argument_keeps_spaces_and_uses_backslashes() {
        assert_eq!(
            explorer_select_arg("C:/Users/An Nguyen/My Project/a b.txt"),
            r#"/select,"C:\Users\An Nguyen\My Project\a b.txt""#
        );
    }

    #[test]
    fn matches_windows_tasklist_csv_pid_without_substring_false_positives() {
        let output = "\"saint-server.exe\",\"1234\",\"Console\",\"1\",\"42,100 K\"\r\n";
        assert!(tasklist_csv_contains_pid(output, 1234));
        assert!(!tasklist_csv_contains_pid(output, 123));
        assert!(!tasklist_csv_contains_pid(output, 1));
        assert!(!tasklist_csv_contains_pid("INFO: No tasks are running.\r\n", 1234));
    }

    #[test]
    fn reports_current_process_alive() {
        assert!(is_pid_alive(std::process::id()));
        assert!(!is_pid_alive(0));
    }
}
