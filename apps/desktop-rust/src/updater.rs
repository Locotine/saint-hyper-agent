// FILE: updater.rs
// Purpose: Stable-only desktop update state coordinator wrapping `tauri-plugin-updater`
//          (Option 3.2-A: Saint Beta removed; only production Stable channel remains).
// Layer: Desktop Auto-Updater state machine.

use serde::{Deserialize, Serialize};
use std::future::Future;
use std::sync::Mutex;

pub const SAINT_RELEASES_URL: &str = "https://github.com/Locotine/saint-hyper-agent/releases";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopUpdateState {
    pub enabled: bool,
    pub status: String,
    pub current_version: String,
    pub host_arch: String,
    pub app_arch: String,
    pub running_under_arm64_translation: bool,
    pub available_version: Option<String>,
    pub downloaded_version: Option<String>,
    pub download_percent: Option<f64>,
    pub checked_at: Option<String>,
    pub message: Option<String>,
    pub error_context: Option<String>,
    pub can_retry: bool,
    pub install_failure_count: u32,
    pub flavor: String,
    pub release_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopUpdateActionResult {
    pub accepted: bool,
    pub completed: bool,
    pub state: DesktopUpdateState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSemver {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<String>,
}

fn parse_semver(version: &str) -> Option<ParsedSemver> {
    let trimmed = version.trim().trim_start_matches('v');
    let without_build = trimmed.split('+').next().unwrap_or(trimmed);
    let (core, prerelease) = match without_build.split_once('-') {
        Some((c, pre)) if !pre.is_empty() => (c, Some(pre.to_string())),
        Some(_) => return None,
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(ParsedSemver {
        major,
        minor,
        patch,
        prerelease,
    })
}

pub fn is_update_version_allowed_for_stable(candidate_version: &str) -> bool {
    parse_semver(candidate_version)
        .map(|v| v.prerelease.is_none())
        .unwrap_or(false)
}

pub fn is_update_version_newer(current_version: &str, candidate_version: &str) -> bool {
    let (Some(curr), Some(cand)) = (parse_semver(current_version), parse_semver(candidate_version))
    else {
        return candidate_version.trim() != current_version.trim();
    };
    if cand.major != curr.major {
        return cand.major > curr.major;
    }
    if cand.minor != curr.minor {
        return cand.minor > curr.minor;
    }
    if cand.patch != curr.patch {
        return cand.patch > curr.patch;
    }
    curr.prerelease.is_some() && cand.prerelease.is_none()
}

pub fn now_iso8601() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Calculate UTC calendar components from Unix epoch seconds (Howard Hinnant's algorithm)
    let days = (secs / 86_400) as i64;
    let rem_secs = secs % 86_400;
    let hours = rem_secs / 3600;
    let minutes = (rem_secs % 3600) / 60;
    let seconds = rem_secs % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}T{hours:02}:{minutes:02}:{seconds:02}Z")
}

fn detect_rosetta_translation() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("sysctl")
            .args(["-n", "sysctl.proc_translated"])
            .output()
            .ok()
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|s| s.trim() == "1")
            .unwrap_or(false)
    }

    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// The update to install: what the check offers when that is newer, or the one downloaded before
/// when the check failed, so a finished download also installs offline.
pub fn choose_update_to_install<U>(
    check: Result<Option<U>, String>,
    downloaded: Option<U>,
    is_newer: impl Fn(&U) -> bool,
) -> Option<U> {
    match check {
        Ok(offered) => offered.filter(is_newer),
        Err(_) => downloaded,
    }
}

/// Stops the server only once the installer is in hand: a failed download leaves the app working.
pub async fn fetch_installer_then_stop(
    fetch: impl Future<Output = Result<Vec<u8>, String>>,
    stop: impl Future<Output = ()>,
) -> Result<Vec<u8>, String> {
    let bytes = fetch.await?;
    stop.await;
    Ok(bytes)
}

pub struct UpdaterCoordinator {
    state: Mutex<DesktopUpdateState>,
    install_in_flight: Mutex<bool>,
    downloaded_payload: Mutex<Option<(String, Vec<u8>)>>,
    /// What the payload came from. It installs the payload without asking the server again.
    downloaded_update: Mutex<Option<tauri_plugin_updater::Update>>,
}

impl UpdaterCoordinator {
    pub fn new() -> Self {
        let app_arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else if cfg!(target_arch = "x86_64") {
            "x64"
        } else {
            "other"
        };
        let running_under_arm64_translation = detect_rosetta_translation();
        let host_arch = if running_under_arm64_translation {
            "arm64"
        } else {
            app_arch
        };

        let disabled_by_env = std::env::var("SAINT_DISABLE_AUTO_UPDATE")
            .ok()
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        let enabled = !cfg!(debug_assertions) && !disabled_by_env;
        let disabled_reason = if disabled_by_env {
            Some(
                "Automatic updates are disabled by the SAINT_DISABLE_AUTO_UPDATE setting."
                    .to_string(),
            )
        } else if cfg!(debug_assertions) {
            Some("Automatic updates are only available in packaged production builds.".to_string())
        } else {
            None
        };

        let initial = DesktopUpdateState {
            enabled,
            status: if enabled {
                "idle".to_string()
            } else {
                "disabled".to_string()
            },
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            host_arch: host_arch.to_string(),
            app_arch: app_arch.to_string(),
            running_under_arm64_translation,
            available_version: None,
            downloaded_version: None,
            download_percent: None,
            checked_at: None,
            message: disabled_reason,
            error_context: None,
            can_retry: false,
            install_failure_count: 0,
            flavor: "production".to_string(),
            release_url: Some(SAINT_RELEASES_URL.to_string()),
        };

        Self {
            state: Mutex::new(initial),
            install_in_flight: Mutex::new(false),
            downloaded_payload: Mutex::new(None),
            downloaded_update: Mutex::new(None),
        }
    }

    #[cfg(test)]
    fn set_enabled_for_test(&self, enabled: bool) {
        let mut guard = self.state.lock().expect("updater mutex poisoned");
        guard.enabled = enabled;
        if enabled && guard.status == "disabled" {
            guard.status = "idle".to_string();
            guard.message = None;
        }
    }

    pub fn store_downloaded_payload(&self, version: String, bytes: Vec<u8>) {
        if let Ok(mut guard) = self.downloaded_payload.lock() {
            *guard = Some((version, bytes));
        }
    }

    pub fn take_downloaded_payload(&self, expected_version: &str) -> Option<Vec<u8>> {
        let guard = self.downloaded_payload.lock().ok()?;
        match guard.as_ref() {
            Some((ver, bytes)) if ver == expected_version => Some(bytes.clone()),
            _ => None,
        }
    }

    pub fn store_downloaded_update(&self, update: tauri_plugin_updater::Update) {
        if let Ok(mut guard) = self.downloaded_update.lock() {
            *guard = Some(update);
        }
    }

    pub fn downloaded_update(&self) -> Option<tauri_plugin_updater::Update> {
        self.downloaded_update.lock().ok()?.clone()
    }

    pub fn clear_downloaded_payload(&self) {
        if let Ok(mut guard) = self.downloaded_payload.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.downloaded_update.lock() {
            *guard = None;
        }
    }

    pub fn get_state(&self) -> DesktopUpdateState {
        self.state.lock().expect("updater mutex poisoned").clone()
    }

    pub fn begin_check(&self) -> (bool, DesktopUpdateState) {
        let mut guard = self.state.lock().expect("updater mutex poisoned");
        let in_flight = *self
            .install_in_flight
            .lock()
            .expect("updater install mutex poisoned");
        if !guard.enabled
            || in_flight
            || matches!(guard.status.as_str(), "checking" | "downloading" | "downloaded")
        {
            return (false, guard.clone());
        }
        guard.status = "checking".to_string();
        guard.message = None;
        guard.error_context = None;
        guard.can_retry = false;
        (true, guard.clone())
    }

    pub fn mark_up_to_date(&self, timestamp_iso: String) -> DesktopUpdateState {
        let mut guard = self.state.lock().expect("updater mutex poisoned");
        *self
            .install_in_flight
            .lock()
            .expect("updater install mutex poisoned") = false;
        self.clear_downloaded_payload();
        guard.status = "up-to-date".to_string();
        guard.checked_at = Some(timestamp_iso);
        guard.available_version = None;
        guard.downloaded_version = None;
        guard.download_percent = None;
        guard.message = None;
        guard.error_context = None;
        guard.can_retry = false;
        guard.clone()
    }

    pub fn mark_available(&self, version: String, timestamp_iso: String) -> DesktopUpdateState {
        let mut guard = self.state.lock().expect("updater mutex poisoned");
        *self
            .install_in_flight
            .lock()
            .expect("updater install mutex poisoned") = false;
        self.clear_downloaded_payload();
        guard.status = "available".to_string();
        guard.available_version = Some(version);
        guard.downloaded_version = None;
        guard.download_percent = None;
        guard.checked_at = Some(timestamp_iso);
        guard.message = None;
        guard.error_context = None;
        guard.can_retry = false;
        guard.clone()
    }

    pub fn begin_download(&self) -> (bool, DesktopUpdateState) {
        let mut guard = self.state.lock().expect("updater mutex poisoned");
        let in_flight = *self
            .install_in_flight
            .lock()
            .expect("updater install mutex poisoned");
        if !guard.enabled
            || in_flight
            || guard.status != "available"
            || guard.available_version.is_none()
        {
            return (false, guard.clone());
        }
        guard.status = "downloading".to_string();
        guard.download_percent = Some(0.0);
        guard.message = None;
        guard.error_context = None;
        guard.can_retry = false;
        (true, guard.clone())
    }

    pub fn update_download_progress(&self, percent: f64) -> DesktopUpdateState {
        let mut guard = self.state.lock().expect("updater mutex poisoned");
        guard.status = "downloading".to_string();
        guard.download_percent = Some(percent.clamp(0.0, 100.0));
        guard.clone()
    }

    pub fn mark_downloaded(&self, version: String) -> DesktopUpdateState {
        let mut guard = self.state.lock().expect("updater mutex poisoned");
        guard.status = "downloaded".to_string();
        guard.downloaded_version = Some(version);
        guard.download_percent = Some(100.0);
        guard.message = None;
        guard.error_context = None;
        guard.can_retry = false;
        guard.clone()
    }

    pub fn begin_install(&self) -> (bool, DesktopUpdateState) {
        let mut guard = self.state.lock().expect("updater mutex poisoned");
        let mut in_flight = self
            .install_in_flight
            .lock()
            .expect("updater install mutex poisoned");
        if !guard.enabled
            || *in_flight
            || guard.status != "downloaded"
            || guard.downloaded_version.is_none()
        {
            return (false, guard.clone());
        }
        *in_flight = true;
        // Keep status as "downloaded" to match DesktopUpdateStatus contract (never emit "installing").
        guard.status = "downloaded".to_string();
        guard.message = None;
        guard.error_context = None;
        guard.can_retry = false;
        (true, guard.clone())
    }

    pub fn mark_error(&self, context: &str, message: String) -> DesktopUpdateState {
        let mut guard = self.state.lock().expect("updater mutex poisoned");
        *self
            .install_in_flight
            .lock()
            .expect("updater install mutex poisoned") = false;
        if context == "install" {
            guard.install_failure_count += 1;
        }
        guard.status = if context == "install" && guard.downloaded_version.is_some() {
            "downloaded".to_string()
        } else if context == "download" && guard.available_version.is_some() {
            "available".to_string()
        } else {
            "error".to_string()
        };
        guard.error_context = Some(context.to_string());
        guard.message = Some(message);
        guard.can_retry = guard.downloaded_version.is_some()
            || guard.available_version.is_some()
            || context == "check";
        guard.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_stable_versions_and_updater_transitions() {
        assert!(is_update_version_allowed_for_stable("1.2.0"));
        assert!(!is_update_version_allowed_for_stable("1.2.0-beta.1"));
        assert!(is_update_version_newer("1.1.17", "1.1.18"));
        assert!(!is_update_version_newer("1.1.17", "1.1.17"));
        assert!(is_update_version_newer("1.2.0-beta.1", "1.2.0"));

        let coord = UpdaterCoordinator::new();
        coord.set_enabled_for_test(true);

        let (accepted_check, checking) = coord.begin_check();
        assert!(accepted_check);
        assert_eq!(checking.status, "checking");
        // Duplicate check while checking is rejected
        let (dup_check, _) = coord.begin_check();
        assert!(!dup_check);

        let avail = coord.mark_available("1.2.0".to_string(), "2026-11-06T00:00:00Z".to_string());
        assert_eq!(avail.status, "available");
        assert_eq!(avail.available_version.as_deref(), Some("1.2.0"));

        let (accepted_dl, _) = coord.begin_download();
        assert!(accepted_dl);
        let (dup_dl, _) = coord.begin_download();
        assert!(!dup_dl);

        coord.store_downloaded_payload("1.2.0".to_string(), vec![1, 2, 3, 4]);
        let downloaded = coord.mark_downloaded("1.2.0".to_string());
        assert_eq!(downloaded.status, "downloaded");
        assert_eq!(downloaded.download_percent, Some(100.0));

        // begin_check while downloaded is rejected so downloaded state is not clobbered
        let (check_while_downloaded, _) = coord.begin_check();
        assert!(!check_while_downloaded);

        let (accepted_install, installing) = coord.begin_install();
        assert!(accepted_install);
        assert_eq!(installing.status, "downloaded");
        assert_eq!(coord.take_downloaded_payload("1.2.0"), Some(vec![1, 2, 3, 4]));

        // Install error preserves "downloaded" status and sets can_retry = true
        let err_state = coord.mark_error("install", "disk busy".to_string());
        assert_eq!(err_state.status, "downloaded");
        assert!(err_state.can_retry);
        assert_eq!(err_state.install_failure_count, 1);
    }

    #[test]
    fn manual_check_result_can_start_download_and_stalled_download_can_retry() {
        let coord = UpdaterCoordinator::new();
        coord.set_enabled_for_test(true);

        // desktop_update_check starts the download as soon as a check finds an update.
        let (accepted_check, _) = coord.begin_check();
        assert!(accepted_check);
        coord.mark_available("1.3.0".to_string(), "2026-11-16T00:00:00Z".to_string());
        let (accepted_dl, downloading) = coord.begin_download();
        assert!(accepted_dl);
        assert_eq!(downloading.status, "downloading");

        // A stalled or timed-out download returns to "available" with a retryable error
        // instead of staying in "downloading".
        let stalled = coord.mark_error("download", "Update download stalled".to_string());
        assert_eq!(stalled.status, "available");
        assert_eq!(stalled.error_context.as_deref(), Some("download"));
        assert!(stalled.can_retry);
        let (retry_dl, _) = coord.begin_download();
        assert!(retry_dl);

        // A check that times out leaves the poll loop free to check again.
        coord.mark_error("download", "again".to_string());
        let (recheck, _) = coord.begin_check();
        assert!(recheck);
        let timed_out = coord.mark_error("check", "Timed out".to_string());
        assert!(timed_out.can_retry);
        let (recheck_again, _) = coord.begin_check();
        assert!(recheck_again);
    }

    #[test]
    fn install_prefers_a_newer_offer_and_falls_back_to_the_download_only_offline() {
        let newer = |version: &&str| is_update_version_newer("2.0.3", version);
        let downloaded = Some("2.0.4");
        let choose = |check| choose_update_to_install(check, downloaded, newer);

        assert_eq!(choose(Ok(Some("2.0.4"))), Some("2.0.4"));
        // A later release replaced the downloaded one.
        assert_eq!(choose(Ok(Some("2.0.5"))), Some("2.0.5"));
        assert_eq!(choose(Err("offline".to_string())), Some("2.0.4"));
        // The release was pulled: the server answered, so its answer counts.
        assert_eq!(choose(Ok(None)), None);
        assert_eq!(choose(Ok(Some("2.0.3"))), None);
    }

    #[tokio::test]
    async fn server_stops_only_after_the_installer_is_in_hand() {
        let steps = Mutex::new(Vec::new());
        let step = |name: &'static str| steps.lock().unwrap().push(name);

        let failed = fetch_installer_then_stop(
            async {
                step("download");
                Err("stalled".to_string())
            },
            async { step("stop") },
        )
        .await;
        assert_eq!(failed, Err("stalled".to_string()));
        assert_eq!(*steps.lock().unwrap(), ["download"]);

        steps.lock().unwrap().clear();
        let fetched = fetch_installer_then_stop(
            async {
                step("download");
                // The server must keep running for as long as the download takes.
                tokio::task::yield_now().await;
                step("downloaded");
                Ok(vec![1, 2])
            },
            async { step("stop") },
        )
        .await;
        assert_eq!(fetched, Ok(vec![1, 2]));
        assert_eq!(*steps.lock().unwrap(), ["download", "downloaded", "stop"]);
    }

    #[test]
    fn a_superseded_download_keeps_its_payload_until_the_new_one_arrives() {
        let coord = UpdaterCoordinator::new();
        coord.set_enabled_for_test(true);
        coord.begin_check();
        coord.mark_available("2.0.4".to_string(), "2026-12-25T00:00:00Z".to_string());
        coord.begin_download();
        coord.store_downloaded_payload("2.0.4".to_string(), vec![4]);
        coord.mark_downloaded("2.0.4".to_string());
        assert!(coord.begin_install().0);

        // 2.0.5 is offered at install time and its download fails: 2.0.4 can still be installed.
        assert_eq!(coord.take_downloaded_payload("2.0.5"), None);
        coord.update_download_progress(40.0);
        let failed = coord.mark_error("install", "stalled".to_string());
        assert_eq!(failed.status, "downloaded");
        assert_eq!(failed.downloaded_version.as_deref(), Some("2.0.4"));
        assert_eq!(coord.take_downloaded_payload("2.0.4"), Some(vec![4]));
        assert!(coord.begin_install().0);
    }
}
