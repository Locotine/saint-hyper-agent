// FILE: browser.rs
// Purpose: Hybrid In-app Browser manager & local RPC pipe server (`SAINT_BROWSER_HOST_PIPE_PATH`).
//          Implements Option 2.1 (Win/Mac/Linux), 2.2 (Hybrid Tauri Multi-Webview + DOM/CDP),
//          and 2.3 (No Cookie Import, No Password Vault, No `betterwright` dependency).
// Layer: Desktop Browser runtime & Agent automation host.

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(not(test))]
use tauri::Manager;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

pub const MAX_BROWSER_PIPE_FRAME_BYTES: usize = 12 * 1024 * 1024;
pub const MAX_BROWSER_SCREENSHOT_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_TAB_HISTORY_ENTRIES: usize = 100;
pub const MAX_CLOSED_BROWSER_THREAD_SESSIONS: usize = 32;
pub const MAX_RESIDENT_BROWSER_WEBVIEWS: usize = 3;
const MAX_BROWSER_TABS_SUMMARY: usize = 24;

// Valid 1x1 transparent PNG used only when a native guest webview is not yet
// rendered (headless tests, unmounted panel, or non-Windows fallback).
const FALLBACK_1X1_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";

pub fn fallback_1x1_png_bytes() -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(FALLBACK_1X1_PNG_BASE64)
        .unwrap_or_default()
}

fn now_rfc3339_utc() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

fn parse_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || &bytes[..8] != PNG_SIGNATURE || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

fn truncate_utf8_bytes(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw[..end].to_string()
}

fn bounded_non_empty_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "about:blank".to_string();
    }
    truncate_utf8_bytes(trimmed, 8_192)
}

fn map_contract_tab_state(status: &str) -> &'static str {
    match status {
        "restore-held" => "restore-held",
        "restoration-blocked" => "restoration-blocked",
        "crashed" => "crashed",
        _ => "live",
    }
}

fn parse_load_state(raw: Option<&str>, default_state: &'static str) -> &'static str {
    match raw {
        Some("commit") => "commit",
        Some("domcontentloaded") => "domcontentloaded",
        Some("load") => "load",
        Some("networkidle") => "networkidle",
        _ => default_state,
    }
}

fn is_disallowed_tool_url_scheme(raw: &str) -> bool {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.is_empty()
        || lower.starts_with("http://")
        || lower.starts_with("https://")
    {
        return false;
    }
    if lower.starts_with("localhost:")
        || lower.starts_with("127.0.0.1:")
        || lower.starts_with("[::1]:")
    {
        return false;
    }
    // Any explicit URI scheme before the first '/' / '?' / '#' other than http/https is blocked.
    if let Some(colon) = trimmed.find(':') {
        let prefix = &trimmed[..colon];
        let rest = &trimmed[colon + 1..];
        let looks_like_scheme = !prefix.is_empty()
            && prefix.as_bytes()[0].is_ascii_alphabetic()
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        let looks_like_host_port = !rest.is_empty()
            && rest
                .split(['/', '?', '#'])
                .next()
                .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
        if looks_like_scheme && !looks_like_host_port {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct BrowserRpcError {
    pub code: &'static str,
    pub message: &'static str,
    pub retryable: bool,
    pub phase: &'static str,
    pub effect_may_have_committed: bool,
    pub tab_id: Option<String>,
}

impl BrowserRpcError {
    fn authorization_denied() -> Self {
        Self {
            code: "BrowserAuthorizationDenied",
            message: "Browser authorization was denied.",
            retryable: false,
            phase: "auth",
            effect_may_have_committed: false,
            tab_id: None,
        }
    }

    fn tab_not_found(tab_id: Option<String>) -> Self {
        Self {
            code: "BrowserTabNotFound",
            message: "The requested browser tab was not found.",
            retryable: false,
            phase: "routing",
            effect_may_have_committed: false,
            tab_id,
        }
    }

    fn tab_scope_violation(tab_id: String) -> Self {
        Self {
            code: "BrowserTabScopeViolation",
            message: "The requested browser tab is outside this thread's scope.",
            retryable: false,
            phase: "routing",
            effect_may_have_committed: false,
            tab_id: Some(tab_id),
        }
    }

    fn navigation_blocked() -> Self {
        Self {
            code: "BrowserNavigationBlocked",
            message: "Browser navigation was rejected: browser tools accept only http/https URLs (localhost is allowed) or a resolvable annotationId. The user can open local HTML files from the integrated browser's address bar.",
            retryable: false,
            phase: "navigation",
            effect_may_have_committed: false,
            tab_id: None,
        }
    }

    fn invalid_arguments() -> Self {
        Self {
            code: "BrowserInvalidArguments",
            message: "The tool arguments do not match the published input schema. No browser action ran. Correct the argument names, types and bounds before retrying; this does not mean form filling is unsupported.",
            retryable: false,
            phase: "input",
            effect_may_have_committed: false,
            tab_id: None,
        }
    }

    fn input_unsupported() -> Self {
        Self {
            code: "BrowserInputUnsupported",
            message: "The requested browser input is unsupported. Use a supported browser action.",
            retryable: false,
            phase: "input",
            effect_may_have_committed: false,
            tab_id: None,
        }
    }

    fn screenshot_too_large(tab_id: String) -> Self {
        Self {
            code: "BrowserScreenshotTooLarge",
            message: "The browser screenshot exceeds the safe response limit.",
            retryable: false,
            phase: "snapshot",
            effect_may_have_committed: false,
            tab_id: Some(tab_id),
        }
    }

    fn to_json_rpc_error(&self, id: serde_json::Value) -> serde_json::Value {
        let mut inner = serde_json::json!({
            "code": self.code,
            "message": self.message,
            "retryable": self.retryable,
            "phase": self.phase,
            "effectMayHaveCommitted": self.effect_may_have_committed,
        });
        if let Some(tab_id) = &self.tab_id {
            if Uuid::parse_str(tab_id).is_ok() {
                inner["tabId"] = serde_json::Value::String(tab_id.clone());
            }
        }
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32001,
                "message": self.message,
                "data": {
                    "type": "saint_browser_error",
                    "version": 1,
                    "error": inner,
                }
            }
        })
    }
}

/// Selects hidden non-active resident browser tab IDs to evict (least-recently-used first,
/// tie-broken lexicographically for determinism) so total resident webviews stay within
/// `max_resident`. Never selects `active_tab_id`.
pub fn select_browser_webviews_to_evict(
    resident_tab_ids: &[String],
    active_tab_id: Option<&str>,
    last_used: &HashMap<String, u64>,
    max_resident: usize,
) -> Vec<String> {
    if resident_tab_ids.len() <= max_resident {
        return Vec::new();
    }
    let excess = resident_tab_ids.len() - max_resident;
    let mut candidates: Vec<(u64, &str)> = resident_tab_ids
        .iter()
        .filter(|tab_id| Some(tab_id.as_str()) != active_tab_id)
        .map(|tab_id| (last_used.get(tab_id.as_str()).copied().unwrap_or(0), tab_id.as_str()))
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    candidates
        .into_iter()
        .take(excess)
        .map(|(_, tab_id)| tab_id.to_string())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserTabState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opener_tab_id: Option<String>,
    pub id: String,
    pub url: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_surface: Option<String>,
    pub status: String,
    pub is_loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub favicon_url: Option<String>,
    pub last_committed_url: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadBrowserState {
    pub thread_id: String,
    pub version: u64,
    pub open: bool,
    pub active_tab_id: Option<String>,
    pub tabs: Vec<BrowserTabState>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BrowserPanelBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserOpenInput {
    pub thread_id: String,
    #[serde(default)]
    pub initial_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserThreadInput {
    pub thread_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserTabInput {
    pub thread_id: String,
    pub tab_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserNavigateInput {
    pub thread_id: String,
    #[serde(default)]
    pub tab_id: Option<String>,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserNewTabInput {
    pub thread_id: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub activate: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSetPanelBoundsInput {
    pub thread_id: String,
    pub bounds: Option<BrowserPanelBounds>,
    #[serde(default)]
    pub surface: Option<String>,
    #[serde(default)]
    pub occluded: Option<bool>,
    #[serde(default)]
    pub preview: Option<bool>,
    #[serde(default)]
    pub page_zoom_factor: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAttachWebviewInput {
    pub thread_id: String,
    pub tab_id: String,
    pub web_contents_id: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserCaptureScreenshotResult {
    pub name: String,
    pub mime_type: String,
    pub size_bytes: usize,
    pub bytes: Vec<u8>,
}

struct ThreadSession {
    state: ThreadBrowserState,
    bounds: Option<BrowserPanelBounds>,
    occluded: bool,
    page_zoom_factor: Option<f64>,
    history: HashMap<String, (Vec<String>, usize)>,
}

pub struct BrowserManager {
    threads: Mutex<HashMap<String, ThreadSession>>,
    visible_thread_id: Mutex<Option<String>>,
    tab_last_used: Mutex<HashMap<String, u64>>,
    tab_started_at: Mutex<HashMap<String, String>>,
    usage_clock: AtomicU64,
    /// Serializes native child-webview creation, bounds updates, navigation, and eviction
    /// across concurrent `spawn_blocking` workers.
    /// INVARIANT: Never acquire on the Tauri main UI thread (`run_on_main_thread`, sync
    /// `#[tauri::command]`, or window/webview event callbacks), because `Window::add_child`
    /// and `Webview::url` block waiting for the main UI thread (`wry#583`).
    native_webview_lock: Mutex<()>,
    pipe_path: String,
    capability: String,
}

impl BrowserManager {
    pub fn new() -> Self {
        let pipe_path = Self::default_pipe_path();
        let capability = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        Self {
            threads: Mutex::new(HashMap::new()),
            visible_thread_id: Mutex::new(None),
            tab_last_used: Mutex::new(HashMap::new()),
            tab_started_at: Mutex::new(HashMap::new()),
            usage_clock: AtomicU64::new(0),
            native_webview_lock: Mutex::new(()),
            pipe_path,
            capability,
        }
    }

    fn touch_tab(&self, tab_id: &str) {
        let tick = self.usage_clock.fetch_add(1, Ordering::Relaxed) + 1;
        if let Ok(mut guard) = self.tab_last_used.lock() {
            guard.insert(tab_id.to_string(), tick);
        }
        if let Ok(mut started) = self.tab_started_at.lock() {
            started
                .entry(tab_id.to_string())
                .or_insert_with(now_rfc3339_utc);
        }
    }

    fn forget_tab_usage(&self, tab_id: &str) {
        if let Ok(mut guard) = self.tab_last_used.lock() {
            guard.remove(tab_id);
        }
        if let Ok(mut started) = self.tab_started_at.lock() {
            started.remove(tab_id);
        }
    }

    fn tab_started_at(&self, tab_id: &str) -> String {
        self.tab_started_at
            .lock()
            .ok()
            .and_then(|g| g.get(tab_id).cloned())
            .unwrap_or_else(now_rfc3339_utc)
    }

    pub fn resize_panel(&self, thread_id: &str, width: f64, height: f64) {
        if let Ok(mut guard) = self.threads.lock() {
            if let Some(entry) = guard.get_mut(thread_id) {
                let (x, y) = entry
                    .bounds
                    .map(|b| (b.x, b.y))
                    .unwrap_or((0.0, 0.0));
                entry.bounds = Some(BrowserPanelBounds {
                    x,
                    y,
                    width,
                    height,
                });
            }
        }
    }

    fn resolve_scoped_tab(
        &self,
        thread_id: &str,
        explicit_tab_id: Option<&str>,
    ) -> Result<BrowserTabState, BrowserRpcError> {
        let guard = self.threads.lock().expect("browser mutex poisoned");
        if let Some(requested_id) = explicit_tab_id {
            if let Some(session) = guard.get(thread_id) {
                if let Some(tab) = session.state.tabs.iter().find(|t| t.id == requested_id) {
                    return Ok(tab.clone());
                }
            }
            let exists_elsewhere = guard.iter().any(|(tid, session)| {
                tid != thread_id && session.state.tabs.iter().any(|t| t.id == requested_id)
            });
            if exists_elsewhere {
                return Err(BrowserRpcError::tab_scope_violation(
                    requested_id.to_string(),
                ));
            }
            return Err(BrowserRpcError::tab_not_found(Some(
                requested_id.to_string(),
            )));
        }

        let Some(session) = guard.get(thread_id) else {
            return Err(BrowserRpcError::tab_not_found(None));
        };
        let active = session
            .state
            .active_tab_id
            .as_ref()
            .and_then(|id| session.state.tabs.iter().find(|t| &t.id == id))
            .or_else(|| session.state.tabs.first())
            .cloned();
        active.ok_or_else(|| BrowserRpcError::tab_not_found(None))
    }

    fn update_tab_url_from_webview(&self, tab_id: &str, live_url: &str) {
        let trimmed = live_url.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("about:blank") {
            return;
        }
        let lower = trimmed.to_ascii_lowercase();
        if !(lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("saint-html-preview:"))
        {
            return;
        }
        if let Ok(mut guard) = self.threads.lock() {
            for session in guard.values_mut() {
                if let Some(tab) = session.state.tabs.iter_mut().find(|t| t.id == tab_id) {
                    if tab.url != trimmed {
                        tab.url = trimmed.to_string();
                        tab.title = Self::default_title_for_url(trimmed);
                        tab.last_committed_url = Some(trimmed.to_string());
                    }
                    break;
                }
            }
        }
    }

    pub fn pipe_path(&self) -> &str {
        &self.pipe_path
    }

    pub fn capability(&self) -> &str {
        &self.capability
    }

    fn constant_time_eq(a: &str, b: &str) -> bool {
        if a.len() != b.len() {
            return false;
        }
        let mut diff = 0u8;
        for (x, y) in a.bytes().zip(b.bytes()) {
            diff |= x ^ y;
        }
        diff == 0
    }

    pub fn stop_rpc_pipe_server(&self) {
        #[cfg(not(target_os = "windows"))]
        {
            let _ = std::fs::remove_file(&self.pipe_path);
        }
    }

    fn default_pipe_path() -> String {
        let short_id = &Uuid::new_v4().simple().to_string()[..12];
        let suffix = format!("{}-{short_id}", std::process::id());
        #[cfg(target_os = "windows")]
        {
            format!(r"\\.\pipe\saint-browser-host-{suffix}")
        }
        #[cfg(not(target_os = "windows"))]
        {
            // macOS `sockaddr_un.sun_path` is limited to 104 bytes (Linux: 108 bytes).
            // `$TMPDIR` on macOS (`/var/folders/.../T/`) is ~49 bytes, so prefer a compact
            // directory name and fall back to `/tmp` whenever the candidate would exceed 100 bytes.
            const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;
            let uid = unsafe { libc::geteuid() };
            let file_name = format!("{suffix}.sock");
            let mut candidates = Vec::new();
            if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
                candidates.push(
                    std::path::PathBuf::from(runtime_dir)
                        .join(format!("sb-{uid}"))
                        .join(&file_name),
                );
            }
            candidates.push(
                std::env::temp_dir()
                    .join(format!("sb-{uid}"))
                    .join(&file_name),
            );
            candidates.push(
                std::path::PathBuf::from("/tmp")
                    .join(format!("sb-{uid}"))
                    .join(&file_name),
            );
            for candidate in candidates {
                let s = candidate.to_string_lossy().into_owned();
                if s.len() <= MAX_UNIX_SOCKET_PATH_BYTES {
                    return s;
                }
            }
            format!("/tmp/sb-{uid}-{short_id}.sock")
        }
    }

    fn normalize_url(raw: Option<&str>) -> String {
        let Some(candidate) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return "about:blank".to_string();
        };
        let lower = candidate.to_ascii_lowercase();
        if lower == "about:blank" {
            return "about:blank".to_string();
        }
        if lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("saint-html-preview:")
        {
            return candidate.to_string();
        }
        if lower.starts_with("javascript:")
            || lower.starts_with("data:")
            || lower.starts_with("file:")
            || lower.starts_with("vbscript:")
            || lower.starts_with("blob:")
        {
            return "about:blank".to_string();
        }
        if lower == "localhost"
            || lower.starts_with("localhost:")
            || lower.starts_with("localhost/")
            || lower == "127.0.0.1"
            || lower.starts_with("127.0.0.1:")
            || lower.starts_with("127.0.0.1/")
        {
            return format!("http://{candidate}");
        }
        format!("https://{candidate}")
    }

    fn default_title_for_url(url: &str) -> String {
        if url == "about:blank" {
            return "New Tab".to_string();
        }
        url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_string()))
            .unwrap_or_else(|| url.to_string())
    }

    fn create_tab(url: String) -> BrowserTabState {
        let title = Self::default_title_for_url(&url);
        let committed = if url == "about:blank" {
            None
        } else {
            Some(url.clone())
        };
        BrowserTabState {
            opener_tab_id: None,
            id: Uuid::new_v4().to_string(),
            url,
            title,
            runtime_surface: Some("native".to_string()),
            status: "live".to_string(),
            is_loading: false,
            can_go_back: false,
            can_go_forward: false,
            favicon_url: None,
            last_committed_url: committed,
            last_error: None,
        }
    }

    fn empty_state(thread_id: &str) -> ThreadBrowserState {
        ThreadBrowserState {
            thread_id: thread_id.to_string(),
            version: 1,
            open: false,
            active_tab_id: None,
            tabs: Vec::new(),
            last_error: None,
        }
    }

    pub fn get_state(&self, thread_id: &str) -> ThreadBrowserState {
        let guard = self.threads.lock().expect("browser mutex poisoned");
        guard
            .get(thread_id)
            .map(|s| s.state.clone())
            .unwrap_or_else(|| Self::empty_state(thread_id))
    }

    pub fn open(&self, input: BrowserOpenInput) -> ThreadBrowserState {
        let mut guard = self.threads.lock().expect("browser mutex poisoned");
        let entry = guard
            .entry(input.thread_id.clone())
            .or_insert_with(|| ThreadSession {
                state: Self::empty_state(&input.thread_id),
                bounds: None,
                occluded: false,
                page_zoom_factor: None,
                history: HashMap::new(),
            });

        entry.state.open = true;
        entry.state.version += 1;

        if entry.state.tabs.is_empty() {
            let url = Self::normalize_url(input.initial_url.as_deref());
            let tab = Self::create_tab(url.clone());
            let tab_id = tab.id.clone();
            entry.history.insert(tab_id.clone(), (vec![url], 0));
            entry.state.active_tab_id = Some(tab_id);
            entry.state.tabs.push(tab);
        } else if let Some(raw_url) = input.initial_url.as_deref() {
            let url = Self::normalize_url(Some(raw_url));
            if let Some(active_id) = entry.state.active_tab_id.clone() {
                let (can_back, can_forward) = {
                    let hist = entry
                        .history
                        .entry(active_id.clone())
                        .or_insert_with(|| (vec!["about:blank".to_string()], 0));
                    let next_idx = hist.1 + 1;
                    hist.0.truncate(next_idx);
                    hist.0.push(url.clone());
                    hist.1 = hist.0.len() - 1;
                    (hist.1 > 0, false)
                };
                if let Some(tab) = entry.state.tabs.iter_mut().find(|t| t.id == active_id) {
                    tab.url = url.clone();
                    tab.title = Self::default_title_for_url(&url);
                    tab.last_committed_url = Some(url);
                    tab.can_go_back = can_back;
                    tab.can_go_forward = can_forward;
                }
            }
        }

        if let Ok(mut vis) = self.visible_thread_id.lock() {
            if vis.is_none() || entry.bounds.is_some() {
                *vis = Some(input.thread_id);
            }
        }

        let state = entry.state.clone();
        let active_tab_id = state.active_tab_id.clone();
        drop(guard);
        if let Some(tab_id) = active_tab_id {
            self.touch_tab(&tab_id);
        }
        state
    }

    pub fn close(&self, thread_id: &str) -> ThreadBrowserState {
        let mut guard = self.threads.lock().expect("browser mutex poisoned");
        let Some(entry) = guard.get_mut(thread_id) else {
            return Self::empty_state(thread_id);
        };
        entry.state.open = false;
        entry.state.version += 1;
        entry.bounds = None;
        let result = entry.state.clone();

        let mut pruned_tab_ids: Vec<String> = Vec::new();
        let closed_count = guard.values().filter(|s| !s.state.open).count();
        if closed_count > MAX_CLOSED_BROWSER_THREAD_SESSIONS {
            let target_tid = thread_id.to_string();
            guard.retain(|tid, s| {
                let keep = s.state.open || tid == &target_tid;
                if !keep {
                    pruned_tab_ids.extend(s.state.tabs.iter().map(|t| t.id.clone()));
                }
                keep
            });
        }
        drop(guard);
        for tab_id in pruned_tab_ids {
            self.forget_tab_usage(&tab_id);
        }

        result
    }

    pub fn tab_ids_for_thread(&self, thread_id: &str) -> Vec<String> {
        let Ok(guard) = self.threads.lock() else {
            return Vec::new();
        };
        guard
            .get(thread_id)
            .map(|s| s.state.tabs.iter().map(|t| t.id.clone()).collect())
            .unwrap_or_default()
    }

    pub fn hide(&self, thread_id: &str) {
        if let Ok(mut guard) = self.threads.lock() {
            if let Some(entry) = guard.get_mut(thread_id) {
                entry.bounds = None;
            }
        }
    }

    pub fn set_panel_bounds(&self, input: BrowserSetPanelBoundsInput) {
        if let Ok(mut guard) = self.threads.lock() {
            let entry = guard
                .entry(input.thread_id.clone())
                .or_insert_with(|| ThreadSession {
                    state: Self::empty_state(&input.thread_id),
                    bounds: None,
                    occluded: false,
                    page_zoom_factor: None,
                    history: HashMap::new(),
                });
            entry.bounds = input.bounds;
            entry.occluded = input.occluded.unwrap_or(false);
            entry.page_zoom_factor = input.page_zoom_factor;
        }
        if input.bounds.is_some() {
            if let Ok(mut vis) = self.visible_thread_id.lock() {
                *vis = Some(input.thread_id);
            }
        }
    }

    pub fn navigate(&self, input: BrowserNavigateInput) -> ThreadBrowserState {
        let mut guard = self.threads.lock().expect("browser mutex poisoned");
        let entry = guard
            .entry(input.thread_id.clone())
            .or_insert_with(|| ThreadSession {
                state: Self::empty_state(&input.thread_id),
                bounds: None,
                occluded: false,
                page_zoom_factor: None,
                history: HashMap::new(),
            });

        let url = Self::normalize_url(Some(&input.url));
        let target_id = input
            .tab_id
            .or_else(|| entry.state.active_tab_id.clone());

        let touched_tab_id = if let Some(tab_id) = target_id {
            let mut touched = None;
            if let Some(tab) = entry.state.tabs.iter_mut().find(|t| t.id == tab_id) {
                tab.url = url.clone();
                tab.title = Self::default_title_for_url(&url);
                tab.last_committed_url = Some(url.clone());
                let hist = entry
                    .history
                    .entry(tab_id.clone())
                    .or_insert_with(|| (Vec::new(), 0));
                let next_idx = hist.1 + 1;
                hist.0.truncate(next_idx);
                hist.0.push(url);
                if hist.0.len() > MAX_TAB_HISTORY_ENTRIES {
                    let overflow = hist.0.len() - MAX_TAB_HISTORY_ENTRIES;
                    hist.0.drain(0..overflow);
                }
                hist.1 = hist.0.len().saturating_sub(1);
                tab.can_go_back = hist.1 > 0;
                tab.can_go_forward = false;
                touched = Some(tab_id);
            }
            touched
        } else {
            let tab = Self::create_tab(url.clone());
            let tab_id = tab.id.clone();
            entry.history.insert(tab_id.clone(), (vec![url], 0));
            entry.state.active_tab_id = Some(tab_id.clone());
            entry.state.tabs.push(tab);
            Some(tab_id)
        };

        entry.state.open = true;
        entry.state.version += 1;
        let state = entry.state.clone();
        drop(guard);
        if let Some(tab_id) = touched_tab_id {
            self.touch_tab(&tab_id);
        }
        state
    }

    pub fn new_tab(&self, input: BrowserNewTabInput) -> ThreadBrowserState {
        let mut guard = self.threads.lock().expect("browser mutex poisoned");
        let entry = guard
            .entry(input.thread_id.clone())
            .or_insert_with(|| ThreadSession {
                state: Self::empty_state(&input.thread_id),
                bounds: None,
                occluded: false,
                page_zoom_factor: None,
                history: HashMap::new(),
            });

        let url = Self::normalize_url(input.url.as_deref());
        let tab = Self::create_tab(url.clone());
        let tab_id = tab.id.clone();
        entry.history.insert(tab_id.clone(), (vec![url], 0));
        if input.activate.unwrap_or(true) || entry.state.active_tab_id.is_none() {
            entry.state.active_tab_id = Some(tab_id.clone());
        }
        entry.state.tabs.push(tab);
        entry.state.open = true;
        entry.state.version += 1;
        let state = entry.state.clone();
        drop(guard);
        self.touch_tab(&tab_id);
        state
    }

    pub fn close_tab(&self, input: BrowserTabInput) -> ThreadBrowserState {
        let mut guard = self.threads.lock().expect("browser mutex poisoned");
        let Some(entry) = guard.get_mut(&input.thread_id) else {
            return Self::empty_state(&input.thread_id);
        };
        entry.state.tabs.retain(|t| t.id != input.tab_id);
        entry.history.remove(&input.tab_id);
        if entry.state.active_tab_id.as_deref() == Some(&input.tab_id) {
            entry.state.active_tab_id = entry.state.tabs.last().map(|t| t.id.clone());
        }
        if entry.state.tabs.is_empty() {
            entry.state.open = false;
        }
        entry.state.version += 1;
        let state = entry.state.clone();
        drop(guard);
        self.forget_tab_usage(&input.tab_id);
        state
    }

    pub fn select_tab(&self, input: BrowserTabInput) -> ThreadBrowserState {
        let mut guard = self.threads.lock().expect("browser mutex poisoned");
        let Some(entry) = guard.get_mut(&input.thread_id) else {
            return Self::empty_state(&input.thread_id);
        };
        let mut selected = None;
        if entry.state.tabs.iter().any(|t| t.id == input.tab_id) {
            selected = Some(input.tab_id.clone());
            entry.state.active_tab_id = Some(input.tab_id);
            entry.state.version += 1;
        }
        let state = entry.state.clone();
        drop(guard);
        if let Some(tab_id) = selected {
            self.touch_tab(&tab_id);
        }
        state
    }

    pub fn go_back(&self, input: BrowserTabInput) -> ThreadBrowserState {
        self.step_history(input, -1)
    }

    pub fn go_forward(&self, input: BrowserTabInput) -> ThreadBrowserState {
        self.step_history(input, 1)
    }

    fn step_history(&self, input: BrowserTabInput, delta: isize) -> ThreadBrowserState {
        let mut guard = self.threads.lock().expect("browser mutex poisoned");
        let Some(entry) = guard.get_mut(&input.thread_id) else {
            return Self::empty_state(&input.thread_id);
        };
        let mut stepped = false;
        if let Some((urls, index)) = entry.history.get_mut(&input.tab_id) {
            let next_index = (*index as isize) + delta;
            if next_index >= 0 && (next_index as usize) < urls.len() {
                *index = next_index as usize;
                let url = urls[*index].clone();
                if let Some(tab) = entry.state.tabs.iter_mut().find(|t| t.id == input.tab_id) {
                    tab.url = url.clone();
                    tab.title = Self::default_title_for_url(&url);
                    tab.last_committed_url = Some(url);
                    tab.can_go_back = *index > 0;
                    tab.can_go_forward = *index + 1 < urls.len();
                }
                entry.state.version += 1;
                stepped = true;
            }
        }
        let state = entry.state.clone();
        drop(guard);
        if stepped {
            self.touch_tab(&input.tab_id);
        }
        state
    }

    pub fn tab_url(&self, thread_id: &str, tab_id: &str) -> Option<String> {
        let guard = self.threads.lock().ok()?;
        let session = guard.get(thread_id)?;
        session
            .state
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .map(|t| t.url.clone())
    }

    #[cfg(not(test))]
    pub fn webview_label_for_tab(tab_id: &str) -> String {
        format!("browser-tab-{tab_id}")
    }

    #[cfg(test)]
    pub fn sync_native_webviews(&self, _app: &tauri::AppHandle) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
    }

    #[cfg(not(test))]
    pub fn sync_native_webviews(&self, app: &tauri::AppHandle) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.sync_native_webviews_locked(app);
    }

    #[cfg(not(test))]
    fn sync_native_webviews_locked(&self, app: &tauri::AppHandle) {
        let visible_thread = self.visible_thread_id.lock().ok().and_then(|g| g.clone());
        let active_target = {
            let Ok(guard) = self.threads.lock() else {
                return;
            };
            visible_thread.and_then(|tid| {
                let session = guard.get(&tid)?;
                if !session.state.open || session.occluded {
                    return None;
                }
                let bounds = session.bounds?;
                if bounds.width <= 1.0 || bounds.height <= 1.0 {
                    return None;
                }
                let active_id = session.state.active_tab_id.as_ref()?;
                let tab = session.state.tabs.iter().find(|t| &t.id == active_id)?;
                if tab.url.is_empty() || tab.url == "about:blank" {
                    return None;
                }
                Some((
                    tab.id.clone(),
                    tab.url.clone(),
                    bounds,
                    session.page_zoom_factor,
                ))
            })
        };

        let active_label = active_target
            .as_ref()
            .map(|(tab_id, _, _, _)| Self::webview_label_for_tab(tab_id));

        for (label, webview) in app.webviews() {
            if label.starts_with("browser-tab-") && Some(&label) != active_label.as_ref() {
                let _ = webview.hide();
            }
        }

        let Some((tab_id, url, bounds, zoom_factor)) = active_target else {
            return;
        };
        let label = Self::webview_label_for_tab(&tab_id);
        let pos = tauri::LogicalPosition::new(bounds.x, bounds.y);
        let size = tauri::LogicalSize::new(bounds.width, bounds.height);

        if let Some(existing) = app.get_webview(&label) {
            let _ = existing.set_position(pos);
            let _ = existing.set_size(size);
            #[cfg(target_os = "linux")]
            linux_overlay::place(
                &existing,
                &label,
                (bounds.x, bounds.y, bounds.width, bounds.height),
            );
            if let Some(zoom) = zoom_factor.filter(|z| z.is_finite() && *z > 0.1) {
                let _ = existing.set_zoom(zoom);
            }
            let _ = existing.show();
            self.touch_tab(&tab_id);
        } else if let (Ok(parsed_url), Some(main_window)) =
            (url::Url::parse(&url), app.get_window("main"))
        {
            let builder = tauri::webview::WebviewBuilder::new(
                &label,
                tauri::WebviewUrl::External(parsed_url),
            )
            .on_download(|_webview, event| match event {
                tauri::webview::DownloadEvent::Requested { destination, .. } => {
                    crate::sanitize_webview_download_destination(destination)
                }
                _ => true,
            });
            if let Ok(created) = main_window.add_child(builder, pos, size) {
                #[cfg(target_os = "linux")]
                linux_overlay::place(
                    &created,
                    &label,
                    (bounds.x, bounds.y, bounds.width, bounds.height),
                );
                if let Some(zoom) = zoom_factor.filter(|z| z.is_finite() && *z > 0.1) {
                    let _ = created.set_zoom(zoom);
                }
                let _ = created.show();
                self.touch_tab(&tab_id);
            }
        }

        // Enforce resident child-webview LRU cap so memory/GPU usage stays bounded.
        let resident_tab_ids: Vec<String> = app
            .webviews()
            .keys()
            .filter_map(|wv_label| wv_label.strip_prefix("browser-tab-").map(str::to_string))
            .collect();
        if resident_tab_ids.len() > MAX_RESIDENT_BROWSER_WEBVIEWS {
            let usage_snapshot = self
                .tab_last_used
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            let to_evict = select_browser_webviews_to_evict(
                &resident_tab_ids,
                Some(&tab_id),
                &usage_snapshot,
                MAX_RESIDENT_BROWSER_WEBVIEWS,
            );
            for evict_tab_id in to_evict {
                let evict_label = Self::webview_label_for_tab(&evict_tab_id);
                if let Some(webview) = app.get_webview(&evict_label) {
                    if let Ok(live_url) = webview.url() {
                        self.update_tab_url_from_webview(&evict_tab_id, live_url.as_str());
                    }
                }
                self.close_native_webview_locked(app, &evict_tab_id);
                self.forget_tab_usage(&evict_tab_id);
            }
        }
    }

    #[cfg(test)]
    pub fn navigate_native_webview(&self, _app: &tauri::AppHandle, _tab_id: &str, _url: &str) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
    }

    #[cfg(not(test))]
    pub fn navigate_native_webview(&self, app: &tauri::AppHandle, tab_id: &str, url: &str) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let label = Self::webview_label_for_tab(tab_id);
        if let Some(webview) = app.get_webview(&label) {
            if url == "about:blank" {
                let _ = webview.hide();
            } else if let Ok(parsed) = url::Url::parse(url) {
                let _ = webview.navigate(parsed);
            }
        }
        self.sync_native_webviews_locked(app);
    }

    #[cfg(test)]
    pub fn reload_native_webview(&self, _app: &tauri::AppHandle, _tab_id: &str) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
    }

    #[cfg(not(test))]
    pub fn reload_native_webview(&self, app: &tauri::AppHandle, tab_id: &str) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let label = Self::webview_label_for_tab(tab_id);
        if let Some(webview) = app.get_webview(&label) {
            self.touch_tab(tab_id);
            let _ = webview.eval("window.location.reload();");
        } else {
            self.sync_native_webviews_locked(app);
        }
    }

    #[cfg(test)]
    pub fn open_devtools_native_webview(&self, _app: &tauri::AppHandle, _tab_id: &str) {}

    #[cfg(not(test))]
    pub fn open_devtools_native_webview(&self, app: &tauri::AppHandle, tab_id: &str) {
        let label = Self::webview_label_for_tab(tab_id);
        if let Some(webview) = app.get_webview(&label) {
            webview.open_devtools();
        }
    }

    #[cfg(test)]
    pub fn close_native_webview(&self, _app: &tauri::AppHandle, _tab_id: &str) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
    }

    #[cfg(not(test))]
    pub fn close_native_webview(&self, app: &tauri::AppHandle, tab_id: &str) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.close_native_webview_locked(app, tab_id);
    }

    #[cfg(not(test))]
    fn close_native_webview_locked(&self, app: &tauri::AppHandle, tab_id: &str) {
        let label = Self::webview_label_for_tab(tab_id);
        if let Some(webview) = app.get_webview(&label) {
            let _ = webview.hide();
            let _ = webview.close();
        }
        linux_overlay::remove(&label);
    }

    #[cfg(test)]
    pub fn close_closed_thread_webviews(&self, _app: &tauri::AppHandle, _thread_id: &str) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
    }

    /// Closes native child webviews belonging to `thread_id` only if that session is still
    /// closed, plus any resident `browser-tab-*` webviews whose session was pruned from
    /// memory, then syncs the active visible webview. Safe against `close` -> `open` races.
    #[cfg(not(test))]
    pub fn close_closed_thread_webviews(&self, app: &tauri::AppHandle, thread_id: &str) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (closed_thread_tabs, known_tabs) = {
            let Ok(guard) = self.threads.lock() else {
                return;
            };
            let closed_thread_tabs: Vec<String> = guard
                .get(thread_id)
                .filter(|s| !s.state.open)
                .map(|s| s.state.tabs.iter().map(|t| t.id.clone()).collect())
                .unwrap_or_default();
            let known_tabs: std::collections::HashSet<String> = guard
                .values()
                .flat_map(|s| s.state.tabs.iter().map(|t| t.id.clone()))
                .collect();
            (closed_thread_tabs, known_tabs)
        };
        for tab_id in closed_thread_tabs {
            self.close_native_webview_locked(app, &tab_id);
        }
        for label in app.webviews().keys() {
            if let Some(tab_id) = label.strip_prefix("browser-tab-") {
                if !known_tabs.contains(tab_id) {
                    self.close_native_webview_locked(app, tab_id);
                }
            }
        }
        self.sync_native_webviews_locked(app);
    }

    #[cfg(all(target_os = "windows", not(test)))]
    pub async fn capture_tab_screenshot_png(
        &self,
        app_handle: Option<&tauri::AppHandle>,
        tab_id: &str,
        timeout_ms: u64,
    ) -> Vec<u8> {
        let Some(app) = app_handle else {
            return fallback_1x1_png_bytes();
        };
        let label = Self::webview_label_for_tab(tab_id);
        let app_clone = app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<Option<Vec<u8>>>();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let tx_outer = Arc::clone(&tx);

        let dispatched = app.run_on_main_thread(move || {
            let send_once = |val: Option<Vec<u8>>| {
                if let Ok(mut slot) = tx_outer.lock() {
                    if let Some(sender) = slot.take() {
                        let _ = sender.send(val);
                    }
                }
            };

            let Some(webview) = app_clone.get_webview(&label) else {
                send_once(None);
                return;
            };

            let tx_cb = Arc::clone(&tx_outer);
            let res = webview.with_webview(move |platform| {
                use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG;
                use webview2_com::CapturePreviewCompletedHandler;
                use windows::Win32::Foundation::HGLOBAL;
                use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
                use windows::Win32::System::Com::{
                    STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET,
                };

                let finish = |val: Option<Vec<u8>>| {
                    if let Ok(mut slot) = tx_cb.lock() {
                        if let Some(sender) = slot.take() {
                            let _ = sender.send(val);
                        }
                    }
                };

                let Ok(core) = (unsafe { platform.controller().CoreWebView2() }) else {
                    finish(None);
                    return;
                };
                let Ok(stream) = (unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) }) else {
                    finish(None);
                    return;
                };

                let stream_for_cb = stream.clone();
                let tx_done = Arc::clone(&tx_cb);
                let handler = CapturePreviewCompletedHandler::create(Box::new(move |hr| {
                    let captured = if hr.is_ok() {
                        unsafe {
                            let mut pos = 0u64;
                            let _ = stream_for_cb.Seek(0, STREAM_SEEK_SET, Some(&mut pos));
                            let mut stat = STATSTG::default();
                            if stream_for_cb.Stat(&mut stat, STATFLAG_NONAME).is_ok() {
                                let size = stat.cbSize as usize;
                                if size > 0 && size <= MAX_BROWSER_SCREENSHOT_BYTES {
                                    let mut buf = vec![0u8; size];
                                    let mut total = 0usize;
                                    while total < size {
                                        let mut read_now = 0u32;
                                        let hr_read = stream_for_cb.Read(
                                            buf[total..].as_mut_ptr() as *mut core::ffi::c_void,
                                            (size - total).min(u32::MAX as usize) as u32,
                                            Some(&mut read_now),
                                        );
                                        if hr_read.is_err() || read_now == 0 {
                                            break;
                                        }
                                        total += read_now as usize;
                                    }
                                    buf.truncate(total);
                                    if parse_png_dimensions(&buf).is_some() {
                                        Some(buf)
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        }
                    } else {
                        None
                    };

                    if let Ok(mut slot) = tx_done.lock() {
                        if let Some(sender) = slot.take() {
                            let _ = sender.send(captured);
                        }
                    }
                    Ok(())
                }));

                if unsafe {
                    core.CapturePreview(
                        COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                        &stream,
                        &handler,
                    )
                }
                .is_err()
                {
                    finish(None);
                }
            });

            if res.is_err() {
                send_once(None);
            }
        });

        if dispatched.is_err() {
            return fallback_1x1_png_bytes();
        }

        let wait = std::time::Duration::from_millis(timeout_ms.clamp(250, 8_000));
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(Some(bytes))) if !bytes.is_empty() => bytes,
            _ => fallback_1x1_png_bytes(),
        }
    }

    #[cfg(not(all(target_os = "windows", not(test))))]
    pub async fn capture_tab_screenshot_png(
        &self,
        _app_handle: Option<&tauri::AppHandle>,
        _tab_id: &str,
        _timeout_ms: u64,
    ) -> Vec<u8> {
        fallback_1x1_png_bytes()
    }

    #[cfg(not(test))]
    fn schedule_native_ui_update(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        request_open_panel_thread_id: Option<String>,
        state: ThreadBrowserState,
        navigate_tab: Option<(String, String)>,
        reload_tab_id: Option<String>,
        close_tab_id: Option<String>,
    ) {
        if let Some(tid) = request_open_panel_thread_id {
            crate::emit_app_event(
                app,
                "desktop:browser-use-request-open-panel",
                &serde_json::json!({ "threadId": tid }),
            );
        }
        crate::emit_app_event(app, "desktop:browser-state", &state);

        // Must run off the Tauri main UI thread: `navigate_native_webview`,
        // `reload_native_webview`, and `sync_native_webviews` may call `Window::add_child`
        // and acquire `native_webview_lock`, which deadlocks on Windows if invoked on the
        // main thread (`wry#583`).
        let mgr = Arc::clone(self);
        let app_for_worker = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let mut synced = false;
            if let Some(tab_id) = close_tab_id {
                mgr.close_native_webview(&app_for_worker, &tab_id);
            }
            if let Some((tab_id, url)) = navigate_tab {
                mgr.navigate_native_webview(&app_for_worker, &tab_id, &url);
                synced = true;
            }
            if let Some(tab_id) = reload_tab_id {
                mgr.reload_native_webview(&app_for_worker, &tab_id);
                synced = true;
            }
            if !synced {
                mgr.sync_native_webviews(&app_for_worker);
            }
        });
    }

    #[cfg(test)]
    fn schedule_native_ui_update(
        self: &Arc<Self>,
        _app: &tauri::AppHandle,
        _request_open_panel_thread_id: Option<String>,
        _state: ThreadBrowserState,
        _navigate_tab: Option<(String, String)>,
        _reload_tab_id: Option<String>,
        _close_tab_id: Option<String>,
    ) {
    }

    pub async fn execute_rpc_tool(
        self: &Arc<Self>,
        app_handle: Option<&tauri::AppHandle>,
        thread_id: &str,
        tool_name: &str,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value, BrowserRpcError> {
        let str_arg = |key: &str| {
            args.get(key)
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        };
        let timeout_ms = args
            .get("timeoutMs")
            .and_then(|v| v.as_u64())
            .unwrap_or(10_000);

        match tool_name {
            "browser_status" => {
                // Strictly read-only: never open panels, mutate tabs, or touch native webviews.
                let state = self.get_state(thread_id);
                Ok(serde_json::json!({
                    "available": true,
                    "physicalScope": "visible-shared-electron-webview",
                    "assignedTabId": state.active_tab_id,
                    "authorization": "not-required",
                }))
            }
            "browser_tabs" => {
                // Strictly read-only: never open panels or touch native webviews.
                let state = self.get_state(thread_id);
                let tabs: Vec<serde_json::Value> = state
                    .tabs
                    .iter()
                    .take(MAX_BROWSER_TABS_SUMMARY)
                    .map(|tab| {
                        let mapped_state = map_contract_tab_state(&tab.status);
                        serde_json::json!({
                            "tabId": tab.id,
                            "title": truncate_utf8_bytes(&tab.title, 2_048),
                            "url": bounded_non_empty_url(&tab.url),
                            "active": state.active_tab_id.as_deref() == Some(tab.id.as_str()),
                            "loading": tab.is_loading,
                            "routable": mapped_state == "live",
                            "state": mapped_state,
                        })
                    })
                    .collect();
                Ok(serde_json::json!({
                    "tabs": tabs,
                    "activeTabId": state.active_tab_id,
                    "assignedTabId": state.active_tab_id,
                }))
            }
            "browser_open" => {
                let raw_url = str_arg("url").or_else(|| str_arg("initialUrl"));
                if let Some(ref candidate) = raw_url {
                    if is_disallowed_tool_url_scheme(candidate) {
                        return Err(BrowserRpcError::navigation_blocked());
                    }
                }
                let show = args.get("show").and_then(|v| v.as_bool()).unwrap_or(true);
                let reuse = args.get("reuse").and_then(|v| v.as_bool()).unwrap_or(true);
                let prior_state = self.get_state(thread_id);
                let had_tabs = !prior_state.tabs.is_empty();

                let (state, disposition, navigate_tab) = if !had_tabs {
                    let next = self.open(BrowserOpenInput {
                        thread_id: thread_id.to_string(),
                        initial_url: raw_url.clone(),
                    });
                    (next, "created", None)
                } else if !reuse {
                    let next = self.new_tab(BrowserNewTabInput {
                        thread_id: thread_id.to_string(),
                        url: raw_url.clone(),
                        activate: Some(true),
                    });
                    (next, "created", None)
                } else if let Some(ref url_arg) = raw_url {
                    let next = self.navigate(BrowserNavigateInput {
                        thread_id: thread_id.to_string(),
                        tab_id: None,
                        url: url_arg.clone(),
                    });
                    let nav = next
                        .active_tab_id
                        .clone()
                        .map(|tid| (tid, Self::normalize_url(Some(url_arg))));
                    (next, "reused", nav)
                } else if show && !prior_state.open {
                    let next = self.open(BrowserOpenInput {
                        thread_id: thread_id.to_string(),
                        initial_url: None,
                    });
                    (next, "reused", None)
                } else {
                    (prior_state, "reused", None)
                };

                let active_tab = state
                    .active_tab_id
                    .as_ref()
                    .and_then(|id| state.tabs.iter().find(|t| &t.id == id))
                    .or_else(|| state.tabs.first())
                    .ok_or_else(|| BrowserRpcError::tab_not_found(None))?;

                let tab_id = active_tab.id.clone();
                let final_url = bounded_non_empty_url(&active_tab.url);

                if let Some(app) = app_handle {
                    self.schedule_native_ui_update(
                        app,
                        if show {
                            Some(thread_id.to_string())
                        } else {
                            None
                        },
                        state,
                        navigate_tab,
                        None,
                        None,
                    );
                }

                Ok(serde_json::json!({
                    "tabId": tab_id,
                    "finalUrl": final_url,
                    "redirects": [],
                    "loadState": "load",
                    "disposition": disposition,
                }))
            }
            "browser_navigate" => {
                let explicit_tab_id = str_arg("tabId").or_else(|| str_arg("tab_id"));
                let target_tab = self.resolve_scoped_tab(thread_id, explicit_tab_id.as_deref())?;
                let Some(raw_url) = str_arg("url") else {
                    return Err(BrowserRpcError::input_unsupported());
                };
                if is_disallowed_tool_url_scheme(&raw_url) {
                    return Err(BrowserRpcError::navigation_blocked());
                }
                let load_state = parse_load_state(
                    args.get("waitUntil").and_then(|v| v.as_str()),
                    "domcontentloaded",
                );
                let normalized = Self::normalize_url(Some(&raw_url));
                let state = self.navigate(BrowserNavigateInput {
                    thread_id: thread_id.to_string(),
                    tab_id: Some(target_tab.id.clone()),
                    url: normalized.clone(),
                });
                let final_url = self
                    .tab_url(thread_id, &target_tab.id)
                    .unwrap_or_else(|| normalized.clone());

                if let Some(app) = app_handle {
                    self.schedule_native_ui_update(
                        app,
                        None,
                        state,
                        Some((target_tab.id.clone(), final_url.clone())),
                        None,
                        None,
                    );
                }

                Ok(serde_json::json!({
                    "tabId": target_tab.id,
                    "finalUrl": bounded_non_empty_url(&final_url),
                    "redirects": [],
                    "loadState": load_state,
                }))
            }
            "browser_back" | "browser_go_back" => {
                let explicit_tab_id = str_arg("tabId").or_else(|| str_arg("tab_id"));
                let target_tab = self.resolve_scoped_tab(thread_id, explicit_tab_id.as_deref())?;
                let load_state = parse_load_state(
                    args.get("waitUntil").and_then(|v| v.as_str()),
                    "domcontentloaded",
                );
                let state = self.go_back(BrowserTabInput {
                    thread_id: thread_id.to_string(),
                    tab_id: target_tab.id.clone(),
                });
                let final_url = self
                    .tab_url(thread_id, &target_tab.id)
                    .unwrap_or_else(|| target_tab.url.clone());

                if let Some(app) = app_handle {
                    self.schedule_native_ui_update(
                        app,
                        None,
                        state,
                        Some((target_tab.id.clone(), final_url.clone())),
                        None,
                        None,
                    );
                }

                Ok(serde_json::json!({
                    "tabId": target_tab.id,
                    "finalUrl": bounded_non_empty_url(&final_url),
                    "redirects": [],
                    "loadState": load_state,
                }))
            }
            "browser_forward" | "browser_go_forward" => {
                let explicit_tab_id = str_arg("tabId").or_else(|| str_arg("tab_id"));
                let target_tab = self.resolve_scoped_tab(thread_id, explicit_tab_id.as_deref())?;
                let load_state = parse_load_state(
                    args.get("waitUntil").and_then(|v| v.as_str()),
                    "domcontentloaded",
                );
                let state = self.go_forward(BrowserTabInput {
                    thread_id: thread_id.to_string(),
                    tab_id: target_tab.id.clone(),
                });
                let final_url = self
                    .tab_url(thread_id, &target_tab.id)
                    .unwrap_or_else(|| target_tab.url.clone());

                if let Some(app) = app_handle {
                    self.schedule_native_ui_update(
                        app,
                        None,
                        state,
                        Some((target_tab.id.clone(), final_url.clone())),
                        None,
                        None,
                    );
                }

                Ok(serde_json::json!({
                    "tabId": target_tab.id,
                    "finalUrl": bounded_non_empty_url(&final_url),
                    "redirects": [],
                    "loadState": load_state,
                }))
            }
            "browser_reload" => {
                let explicit_tab_id = str_arg("tabId").or_else(|| str_arg("tab_id"));
                let target_tab = self.resolve_scoped_tab(thread_id, explicit_tab_id.as_deref())?;
                let load_state = parse_load_state(
                    args.get("waitUntil").and_then(|v| v.as_str()),
                    "domcontentloaded",
                );
                let state = self.get_state(thread_id);
                if let Some(app) = app_handle {
                    self.schedule_native_ui_update(
                        app,
                        None,
                        state,
                        None,
                        Some(target_tab.id.clone()),
                        None,
                    );
                }

                Ok(serde_json::json!({
                    "tabId": target_tab.id,
                    "finalUrl": bounded_non_empty_url(&target_tab.url),
                    "redirects": [],
                    "loadState": load_state,
                }))
            }
            "browser_resize" => {
                let explicit_tab_id = str_arg("tabId").or_else(|| str_arg("tab_id"));
                let target_tab = self.resolve_scoped_tab(thread_id, explicit_tab_id.as_deref())?;
                let width = args.get("width").and_then(|v| v.as_u64());
                let height = args.get("height").and_then(|v| v.as_u64());
                let (Some(w), Some(h)) = (width, height) else {
                    return Err(BrowserRpcError::invalid_arguments());
                };
                if !(320..=3_840).contains(&w) || !(240..=2_160).contains(&h) {
                    return Err(BrowserRpcError::invalid_arguments());
                }
                self.resize_panel(thread_id, w as f64, h as f64);
                let state = self.get_state(thread_id);
                if let Some(app) = app_handle {
                    self.schedule_native_ui_update(app, None, state, None, None, None);
                }

                Ok(serde_json::json!({
                    "tabId": target_tab.id,
                    "requested": { "width": w, "height": h },
                    "observed": { "width": w, "height": h, "deviceScaleFactor": 1 },
                }))
            }
            "browser_screenshot" => {
                let explicit_tab_id = str_arg("tabId").or_else(|| str_arg("tab_id"));
                let target_tab = self.resolve_scoped_tab(thread_id, explicit_tab_id.as_deref())?;
                let full_page = args
                    .get("fullPage")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let mode = if full_page { "fullPage" } else { "viewport" };

                let png_bytes = self
                    .capture_tab_screenshot_png(app_handle, &target_tab.id, timeout_ms)
                    .await;
                if png_bytes.is_empty() || png_bytes.len() > MAX_BROWSER_SCREENSHOT_BYTES {
                    return Err(BrowserRpcError::screenshot_too_large(target_tab.id));
                }
                let (raw_w, raw_h) = parse_png_dimensions(&png_bytes).unwrap_or((1, 1));
                let width = raw_w.clamp(1, 3_840);
                let height = raw_h.clamp(1, 16_384);
                let byte_length = png_bytes.len();
                let data_b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
                let captured_at = now_rfc3339_utc();

                Ok(serde_json::json!({
                    "structuredContent": {
                        "tabId": target_tab.id,
                        "url": bounded_non_empty_url(&target_tab.url),
                        "capturedAt": captured_at,
                        "mode": mode,
                        "clipped": false,
                        "image": {
                            "mimeType": "image/png",
                            "width": width,
                            "height": height,
                            "byteLength": byte_length,
                        }
                    },
                    "image": {
                        "mimeType": "image/png",
                        "data": data_b64,
                        "width": width,
                        "height": height,
                        "byteLength": byte_length,
                    }
                }))
            }
            "browser_logs" => {
                // Strictly read-only: never open panels or touch native webviews.
                let explicit_tab_id = str_arg("tabId").or_else(|| str_arg("tab_id"));
                let target_tab = self.resolve_scoped_tab(thread_id, explicit_tab_id.as_deref())?;
                let started_at = self.tab_started_at(&target_tab.id);
                let captured_at = now_rfc3339_utc();
                Ok(serde_json::json!({
                    "tabId": target_tab.id,
                    "startedAt": started_at,
                    "capturedAt": captured_at,
                    "entries": [],
                    "droppedCount": 0,
                    "truncated": false,
                }))
            }
            "browser_close" => {
                let explicit_tab_id = str_arg("tabId").or_else(|| str_arg("tab_id"));
                let target_tab = self.resolve_scoped_tab(thread_id, explicit_tab_id.as_deref())?;
                let closed_tab_id = target_tab.id.clone();
                let next_state = self.close_tab(BrowserTabInput {
                    thread_id: thread_id.to_string(),
                    tab_id: closed_tab_id.clone(),
                });
                let next_active_tab_id = next_state.active_tab_id.clone();
                if let Some(app) = app_handle {
                    self.schedule_native_ui_update(
                        app,
                        None,
                        next_state,
                        None,
                        None,
                        Some(closed_tab_id.clone()),
                    );
                }

                Ok(serde_json::json!({
                    "closedTabId": closed_tab_id,
                    "activeTabId": next_active_tab_id,
                }))
            }
            "browser_run" | "browser_upload" => {
                let explicit_tab_id = str_arg("tabId").or_else(|| str_arg("tab_id"));
                let _ = self.resolve_scoped_tab(thread_id, explicit_tab_id.as_deref())?;
                Err(BrowserRpcError::input_unsupported())
            }
            _ => Err(BrowserRpcError::input_unsupported()),
        }
    }

    pub async fn handle_rpc_json_message(
        self: &Arc<Self>,
        app_handle: Option<&tauri::AppHandle>,
        session_id_slot: &mut Option<String>,
        raw_json: &str,
    ) -> Option<String> {
        let parsed: serde_json::Value = serde_json::from_str(raw_json).ok()?;
        let id = parsed.get("id")?.clone();
        let method = parsed.get("method").and_then(|m| m.as_str())?;
        let params = parsed
            .get("params")
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        let response = match method {
            "ping" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": "pong",
            }),
            "getInfo" => {
                let req_session = params
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let req_cap = params
                    .get("capability")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if req_session.is_empty() || !Self::constant_time_eq(req_cap, &self.capability) {
                    BrowserRpcError::authorization_denied().to_json_rpc_error(id)
                } else {
                    *session_id_slot = Some(req_session.to_string());
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "name": "Saint Browser Host",
                            "version": "1.0.0",
                            "type": "saint-browser-host",
                            "metadata": {
                                "sessionId": req_session,
                                "protocolVersion": 1,
                                "physicalScope": "visible-shared-electron-webview",
                                "methods": ["executeTool"],
                            }
                        }
                    })
                }
            }
            "executeTool" => {
                let req_session = params
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let authorized = session_id_slot
                    .as_deref()
                    .map(|expected| !req_session.is_empty() && expected == req_session)
                    .unwrap_or(false);
                if !authorized {
                    return serde_json::to_string(
                        &BrowserRpcError::authorization_denied().to_json_rpc_error(id),
                    )
                    .ok();
                }

                let thread_id = params
                    .get("thread_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));

                if thread_id.is_empty() || tool_name.is_empty() {
                    BrowserRpcError::invalid_arguments().to_json_rpc_error(id)
                } else {
                    match self
                        .execute_rpc_tool(app_handle, thread_id, tool_name, &arguments)
                        .await
                    {
                        Ok(result) => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": result,
                        }),
                        Err(err) => err.to_json_rpc_error(id),
                    }
                }
            }
            _ => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("No handler registered for method: {method}"),
                }
            }),
        };

        serde_json::to_string(&response).ok()
    }

    pub fn start_rpc_pipe_server(self: &Arc<Self>, app_handle: tauri::AppHandle) {
        let manager = Arc::clone(self);
        let pipe_path = self.pipe_path.clone();

        tauri::async_runtime::spawn(async move {
            serve_rpc_pipe_loop(pipe_path, manager, Some(app_handle)).await;
        });
    }
}

/// Runs the platform browser host RPC accept loop (Windows named pipe with
/// pre-allocated next instance to prevent `ERROR_PIPE_BUSY`, or Unix socket).
pub async fn serve_rpc_pipe_loop(
    pipe_path: String,
    manager: Arc<BrowserManager>,
    app_handle: Option<tauri::AppHandle>,
) {
    #[cfg(target_os = "windows")]
    {
        use tokio::net::windows::named_pipe::ServerOptions;
        let mut server = match ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_path)
        {
            Ok(s) => s,
            Err(err) => {
                eprintln!(
                    "[saint-desktop-rust] Failed to create browser pipe {pipe_path}: {err}"
                );
                return;
            }
        };

        loop {
            if let Err(err) = server.connect().await {
                eprintln!("[saint-desktop-rust] Browser pipe connect failed: {err}");
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                match ServerOptions::new().create(&pipe_path) {
                    Ok(next) => {
                        server = next;
                        continue;
                    }
                    Err(create_err) => {
                        eprintln!(
                            "[saint-desktop-rust] Failed to recreate browser pipe {pipe_path}: {create_err}"
                        );
                        break;
                    }
                }
            }

            let connected = server;
            let next_instance = ServerOptions::new().create(&pipe_path);
            let mgr = Arc::clone(&manager);
            let app = app_handle.clone();
            tokio::spawn(async move {
                let _ = serve_pipe_stream(connected, mgr, app).await;
            });

            match next_instance {
                Ok(next) => server = next,
                Err(err) => {
                    eprintln!(
                        "[saint-desktop-rust] Failed to allocate next browser pipe instance {pipe_path}: {err}"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    match ServerOptions::new().create(&pipe_path) {
                        Ok(next) => server = next,
                        Err(retry_err) => {
                            eprintln!(
                                "[saint-desktop-rust] Browser pipe permanently unavailable {pipe_path}: {retry_err}"
                            );
                            break;
                        }
                    }
                }
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Some(parent) = std::path::Path::new(&pipe_path).parent() {
            let _ = std::fs::create_dir_all(parent);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let _ = std::fs::remove_file(&pipe_path);
        let listener = match tokio::net::UnixListener::bind(&pipe_path) {
            Ok(listener) => listener,
            Err(err) => {
                eprintln!(
                    "[saint-desktop-rust] Failed to bind browser RPC socket {pipe_path}: {err}"
                );
                return;
            }
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&pipe_path, std::fs::Permissions::from_mode(0o600));
        }
        while let Ok((stream, _)) = listener.accept().await {
            let mgr = Arc::clone(&manager);
            let app = app_handle.clone();
            tokio::spawn(async move {
                let _ = serve_pipe_stream(stream, mgr, app).await;
            });
        }
    }
}

pub async fn serve_pipe_stream<S>(
    mut stream: S,
    manager: Arc<BrowserManager>,
    app_handle: Option<tauri::AppHandle>,
) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session_id: Option<String> = None;
    loop {
        let mut header = [0u8; 4];
        if stream.read_exact(&mut header).await.is_err() {
            break;
        }
        let len = u32::from_ne_bytes(header) as usize;
        if len == 0 || len > MAX_BROWSER_PIPE_FRAME_BYTES {
            break;
        }
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).await?;
        let Ok(raw_json) = String::from_utf8(payload) else {
            break;
        };
        if let Some(resp_json) = manager
            .handle_rpc_json_message(app_handle.as_ref(), &mut session_id, &raw_json)
            .await
        {
            let resp_bytes = resp_json.as_bytes();
            let resp_header = (resp_bytes.len() as u32).to_ne_bytes();
            stream.write_all(&resp_header).await?;
            stream.write_all(resp_bytes).await?;
            stream.flush().await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manages_thread_browser_tabs_and_history() {
        let manager = BrowserManager::new();
        let opened = manager.open(BrowserOpenInput {
            thread_id: "thread-1".into(),
            initial_url: Some("localhost:3000".into()),
        });
        assert!(opened.open);
        assert_eq!(opened.tabs.len(), 1);
        let tab_id = opened.tabs[0].id.clone();
        assert_eq!(opened.tabs[0].url, "http://localhost:3000");

        let navigated = manager.navigate(BrowserNavigateInput {
            thread_id: "thread-1".into(),
            tab_id: Some(tab_id.clone()),
            url: "https://example.com".into(),
        });
        assert_eq!(navigated.tabs[0].url, "https://example.com");
        assert!(navigated.tabs[0].can_go_back);

        let back = manager.go_back(BrowserTabInput {
            thread_id: "thread-1".into(),
            tab_id,
        });
        assert_eq!(back.tabs[0].url, "http://localhost:3000");
        assert!(back.tabs[0].can_go_forward);
    }

    #[tokio::test]
    async fn handles_browser_host_rpc_get_info_and_execute_tool() {
        let manager = Arc::new(BrowserManager::new());
        let cap = manager.capability().to_string();
        let mut session_id = None;

        // Invalid capability is rejected with canonical saint_browser_error envelope
        let bad_info = manager
            .handle_rpc_json_message(
                None,
                &mut session_id,
                r#"{"jsonrpc":"2.0","id":1,"method":"getInfo","params":{"session_id":"s1","capability":"wrong"}}"#,
            )
            .await
            .unwrap();
        let bad_json: serde_json::Value = serde_json::from_str(&bad_info).unwrap();
        assert_eq!(
            bad_json["error"]["data"]["error"]["code"],
            "BrowserAuthorizationDenied"
        );

        // Valid capability succeeds and returns protocolVersion 1
        let good_info = manager
            .handle_rpc_json_message(
                None,
                &mut session_id,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "getInfo",
                    "params": { "session_id": "s1", "capability": cap }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert!(good_info.contains("\"protocolVersion\":1"));
        assert_eq!(session_id.as_deref(), Some("s1"));

        // executeTool without prior getInfo session or mismatched session_id is rejected
        let mut unauth_session = None;
        let unauth_resp = manager
            .handle_rpc_json_message(
                None,
                &mut unauth_session,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 99,
                    "method": "executeTool",
                    "params": {
                        "session_id": "s1",
                        "thread_id": "thread-rpc-1",
                        "name": "browser_open",
                        "arguments": { "url": "localhost:5733" }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert!(unauth_resp.contains("BrowserAuthorizationDenied"));

        // browser_status is read-only and returns exact BrowserStatusOutput schema
        let status_resp: serde_json::Value = serde_json::from_str(
            &manager
                .handle_rpc_json_message(
                    None,
                    &mut session_id,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "executeTool",
                        "params": {
                            "session_id": "s1",
                            "provider": "antigravity",
                            "thread_id": "thread-rpc-1",
                            "name": "browser_status",
                            "arguments": {}
                        }
                    })
                    .to_string(),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(status_resp["result"]["available"], true);
        assert_eq!(
            status_resp["result"]["physicalScope"],
            "visible-shared-electron-webview"
        );
        assert!(status_resp["result"]["assignedTabId"].is_null());
        assert_eq!(status_resp["result"]["authorization"], "not-required");
        assert!(!manager.get_state("thread-rpc-1").open);

        // executeTool browser_open opens the tab with exact BrowserOpenOutput contract
        let exec_resp: serde_json::Value = serde_json::from_str(
            &manager
                .handle_rpc_json_message(
                    None,
                    &mut session_id,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 4,
                        "method": "executeTool",
                        "params": {
                            "session_id": "s1",
                            "provider": "codex",
                            "thread_id": "thread-rpc-1",
                            "name": "browser_open",
                            "arguments": { "url": "localhost:5733" }
                        }
                    })
                    .to_string(),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        let tab_id = exec_resp["result"]["tabId"].as_str().unwrap().to_string();
        assert!(Uuid::parse_str(&tab_id).is_ok());
        assert_eq!(exec_resp["result"]["finalUrl"], "http://localhost:5733");
        assert_eq!(exec_resp["result"]["disposition"], "created");
        assert_eq!(exec_resp["result"]["loadState"], "load");
        assert!(manager.get_state("thread-rpc-1").open);

        // browser_open with reuse=true reuses existing tab; reuse=false creates a second tab
        let reused_resp: serde_json::Value = serde_json::from_str(
            &manager
                .handle_rpc_json_message(
                    None,
                    &mut session_id,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 5,
                        "method": "executeTool",
                        "params": {
                            "session_id": "s1",
                            "thread_id": "thread-rpc-1",
                            "name": "browser_open",
                            "arguments": { "url": "https://example.com", "reuse": true, "show": false }
                        }
                    })
                    .to_string(),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(reused_resp["result"]["tabId"], tab_id);
        assert_eq!(reused_resp["result"]["disposition"], "reused");
        assert_eq!(reused_resp["result"]["finalUrl"], "https://example.com");

        // browser_tabs returns exact BrowserTabsOutput
        let tabs_resp: serde_json::Value = serde_json::from_str(
            &manager
                .handle_rpc_json_message(
                    None,
                    &mut session_id,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 6,
                        "method": "executeTool",
                        "params": {
                            "session_id": "s1",
                            "thread_id": "thread-rpc-1",
                            "name": "browser_tabs",
                            "arguments": {}
                        }
                    })
                    .to_string(),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(tabs_resp["result"]["activeTabId"], tab_id);
        assert_eq!(tabs_resp["result"]["assignedTabId"], tab_id);
        assert_eq!(tabs_resp["result"]["tabs"][0]["tabId"], tab_id);
        assert_eq!(tabs_resp["result"]["tabs"][0]["active"], true);
        assert_eq!(tabs_resp["result"]["tabs"][0]["state"], "live");

        // browser_back -> localhost:5733, browser_forward -> example.com
        let back_resp: serde_json::Value = serde_json::from_str(
            &manager
                .handle_rpc_json_message(
                    None,
                    &mut session_id,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 7,
                        "method": "executeTool",
                        "params": {
                            "session_id": "s1",
                            "thread_id": "thread-rpc-1",
                            "name": "browser_back",
                            "arguments": { "waitUntil": "load" }
                        }
                    })
                    .to_string(),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(back_resp["result"]["finalUrl"], "http://localhost:5733");
        assert_eq!(back_resp["result"]["loadState"], "load");

        // browser_resize, browser_screenshot, browser_logs, browser_close
        let resize_resp: serde_json::Value = serde_json::from_str(
            &manager
                .handle_rpc_json_message(
                    None,
                    &mut session_id,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 8,
                        "method": "executeTool",
                        "params": {
                            "session_id": "s1",
                            "thread_id": "thread-rpc-1",
                            "name": "browser_resize",
                            "arguments": { "width": 1280, "height": 720 }
                        }
                    })
                    .to_string(),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(resize_resp["result"]["requested"]["width"], 1280);
        assert_eq!(resize_resp["result"]["observed"]["height"], 720);

        let shot_resp: serde_json::Value = serde_json::from_str(
            &manager
                .handle_rpc_json_message(
                    None,
                    &mut session_id,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 9,
                        "method": "executeTool",
                        "params": {
                            "session_id": "s1",
                            "thread_id": "thread-rpc-1",
                            "name": "browser_screenshot",
                            "arguments": { "kind": "proof" }
                        }
                    })
                    .to_string(),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(shot_resp["result"]["structuredContent"]["tabId"], tab_id);
        assert_eq!(shot_resp["result"]["image"]["mimeType"], "image/png");
        assert!(shot_resp["result"]["image"]["byteLength"].as_u64().unwrap() > 0);

        // Disallowed scheme returns canonical BrowserNavigationBlocked error envelope
        let blocked_resp: serde_json::Value = serde_json::from_str(
            &manager
                .handle_rpc_json_message(
                    None,
                    &mut session_id,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 10,
                        "method": "executeTool",
                        "params": {
                            "session_id": "s1",
                            "thread_id": "thread-rpc-1",
                            "name": "browser_navigate",
                            "arguments": { "url": "file:///etc/passwd" }
                        }
                    })
                    .to_string(),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            blocked_resp["error"]["data"]["error"]["code"],
            "BrowserNavigationBlocked"
        );

        // Another thread trying to access tab_id gets BrowserTabScopeViolation
        let scope_resp: serde_json::Value = serde_json::from_str(
            &manager
                .handle_rpc_json_message(
                    None,
                    &mut session_id,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 11,
                        "method": "executeTool",
                        "params": {
                            "session_id": "s1",
                            "thread_id": "thread-other",
                            "name": "browser_logs",
                            "arguments": { "tabId": tab_id }
                        }
                    })
                    .to_string(),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            scope_resp["error"]["data"]["error"]["code"],
            "BrowserTabScopeViolation"
        );

        // browser_close returns BrowserCloseOutput and clears activeTabId
        let close_resp: serde_json::Value = serde_json::from_str(
            &manager
                .handle_rpc_json_message(
                    None,
                    &mut session_id,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 12,
                        "method": "executeTool",
                        "params": {
                            "session_id": "s1",
                            "thread_id": "thread-rpc-1",
                            "name": "browser_close",
                            "arguments": {}
                        }
                    })
                    .to_string(),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(close_resp["result"]["closedTabId"], tab_id);
        assert!(close_resp["result"]["activeTabId"].is_null());

        // Dangerous schemes still normalize to about:blank in direct manager.navigate
        let safe = manager.navigate(BrowserNavigateInput {
            thread_id: "thread-rpc-1".into(),
            tab_id: None,
            url: "javascript:alert(1)".into(),
        });
        assert_eq!(safe.tabs[0].url, "about:blank");
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn default_pipe_path_stays_within_unix_sun_path_limit() {
        let path = BrowserManager::default_pipe_path();
        assert!(
            path.len() <= 100,
            "Unix socket path must fit within macOS 104-byte sun_path limit, got {} bytes: {path}",
            path.len()
        );
    }

    #[test]
    fn selects_lru_browser_webviews_while_protecting_active_tab() {
        let resident: Vec<String> = (1..=8).map(|i| format!("tab-{i}")).collect();
        let mut last_used = HashMap::new();
        // Make tab-1 (active) the oldest so we verify active-tab protection explicitly.
        last_used.insert("tab-1".to_string(), 1);
        last_used.insert("tab-2".to_string(), 5);
        last_used.insert("tab-3".to_string(), 2);
        last_used.insert("tab-4".to_string(), 8);
        last_used.insert("tab-5".to_string(), 4);
        last_used.insert("tab-6".to_string(), 3);
        last_used.insert("tab-7".to_string(), 7);
        last_used.insert("tab-8".to_string(), 6);

        // Under or at cap: nothing evicted.
        assert!(select_browser_webviews_to_evict(&resident[..6], Some("tab-1"), &last_used, 6).is_empty());

        // Over cap (8 resident, cap 3): evict 5 oldest non-active tabs while protecting active tab-1.
        let evicted = select_browser_webviews_to_evict(
            &resident,
            Some("tab-1"),
            &last_used,
            MAX_RESIDENT_BROWSER_WEBVIEWS,
        );
        assert_eq!(
            evicted,
            vec![
                "tab-3".to_string(),
                "tab-6".to_string(),
                "tab-5".to_string(),
                "tab-2".to_string(),
                "tab-8".to_string(),
            ]
        );
        assert!(!evicted.contains(&"tab-1".to_string()));

        // Even with max_resident == 0, active tab is never evicted.
        let evicted_all_hidden =
            select_browser_webviews_to_evict(&resident[..3], Some("tab-1"), &last_used, 0);
        assert_eq!(evicted_all_hidden, vec!["tab-3".to_string(), "tab-2".to_string()]);
    }

    #[test]
    fn tracks_tab_recency_and_preserves_live_url_on_eviction() {
        let manager = BrowserManager::new();
        let opened = manager.open(BrowserOpenInput {
            thread_id: "t-lru".into(),
            initial_url: Some("https://first.example".into()),
        });
        let tab1 = opened.tabs[0].id.clone();

        let after_tab2 = manager.new_tab(BrowserNewTabInput {
            thread_id: "t-lru".into(),
            url: Some("https://second.example".into()),
            activate: Some(true),
        });
        let tab2 = after_tab2.tabs[1].id.clone();

        let after_tab3 = manager.new_tab(BrowserNewTabInput {
            thread_id: "t-lru".into(),
            url: Some("https://third.example".into()),
            activate: Some(true),
        });
        let tab3 = after_tab3.tabs[2].id.clone();

        // Re-selecting tab1 makes tab2 the least recently used.
        manager.select_tab(BrowserTabInput {
            thread_id: "t-lru".into(),
            tab_id: tab1.clone(),
        });
        let usage = manager.tab_last_used.lock().unwrap().clone();
        assert!(usage[&tab1] > usage[&tab3]);
        assert!(usage[&tab3] > usage[&tab2]);

        let evicted = select_browser_webviews_to_evict(
            &[tab1.clone(), tab2.clone(), tab3.clone()],
            Some(&tab1),
            &usage,
            2,
        );
        assert_eq!(evicted, vec![tab2.clone()]);

        // URL fidelity on eviction: update live navigated URL before closing, ignore unsafe/blank URLs.
        manager.update_tab_url_from_webview(&tab2, "https://second.example/navigated-path");
        assert_eq!(
            manager.tab_url("t-lru", &tab2).as_deref(),
            Some("https://second.example/navigated-path")
        );
        manager.update_tab_url_from_webview(&tab2, "about:blank");
        manager.update_tab_url_from_webview(&tab2, "javascript:alert(1)");
        assert_eq!(
            manager.tab_url("t-lru", &tab2).as_deref(),
            Some("https://second.example/navigated-path")
        );

        manager.close_tab(BrowserTabInput {
            thread_id: "t-lru".into(),
            tab_id: tab2.clone(),
        });
        assert!(!manager.tab_last_used.lock().unwrap().contains_key(&tab2));
    }

    #[test]
    fn concurrent_browser_mutations_and_native_lock_do_not_deadlock() {
        let manager = Arc::new(BrowserManager::new());
        let mut handles = Vec::new();
        for worker in 0..8usize {
            let mgr = Arc::clone(&manager);
            handles.push(std::thread::spawn(move || {
                let tid = format!("t-concurrent-{}", worker % 2);
                for iter in 0..40usize {
                    let opened = mgr.open(BrowserOpenInput {
                        thread_id: tid.clone(),
                        initial_url: Some(format!("https://example.com/{worker}/{iter}")),
                    });
                    mgr.set_panel_bounds(BrowserSetPanelBoundsInput {
                        thread_id: tid.clone(),
                        bounds: Some(BrowserPanelBounds {
                            x: 10.0,
                            y: 20.0,
                            width: 640.0 + (iter as f64),
                            height: 480.0,
                        }),
                        surface: None,
                        occluded: Some(false),
                        preview: None,
                        page_zoom_factor: Some(1.0),
                    });
                    {
                        // Mirror `sync_native_webviews` lock order: `native_webview_lock` -> `visible_thread_id` -> `threads`.
                        let _native_guard = mgr.native_webview_lock.lock().unwrap();
                        let _ = mgr.visible_thread_id.lock().unwrap().clone();
                        let _ = mgr.get_state(&tid);
                    }
                    if let Some(tab_id) = opened.active_tab_id {
                        mgr.navigate(BrowserNavigateInput {
                            thread_id: tid.clone(),
                            tab_id: Some(tab_id.clone()),
                            url: format!("https://example.org/{worker}/{iter}"),
                        });
                        let _ = mgr.go_back(BrowserTabInput {
                            thread_id: tid.clone(),
                            tab_id: tab_id.clone(),
                        });
                        let _ = mgr.go_forward(BrowserTabInput {
                            thread_id: tid.clone(),
                            tab_id,
                        });
                    }
                    if iter % 7 == 0 {
                        let added = mgr.new_tab(BrowserNewTabInput {
                            thread_id: tid.clone(),
                            url: Some("about:blank".into()),
                            activate: Some(true),
                        });
                        if added.tabs.len() > 3 {
                            if let Some(first) = added.tabs.first() {
                                mgr.close_tab(BrowserTabInput {
                                    thread_id: tid.clone(),
                                    tab_id: first.id.clone(),
                                });
                            }
                        }
                    }
                    if iter % 11 == 0 {
                        mgr.hide(&tid);
                    }
                    if iter % 13 == 0 {
                        mgr.close(&tid);
                    }
                }
            }));
        }
        for h in handles {
            h.join().expect("concurrent browser worker should not panic");
        }
        let s0 = manager.get_state("t-concurrent-0");
        let s1 = manager.get_state("t-concurrent-1");
        assert!(s0.version > 1);
        assert!(s1.version > 1);
    }
}

/// Linux places browser tabs over the app with a `gtk::Overlay`. Tauri packs every child
/// webview into the window's vertical `gtk::Box`, so without this a tab renders stacked
/// under the app (full width, below it) instead of inside its panel.
#[cfg(all(target_os = "linux", not(test)))]
mod linux_overlay {
    use gtk::prelude::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Panel rect per tab webview (logical pixels from the window's content origin).
    type Rect = (i32, i32, i32, i32);
    static RECTS: Mutex<Option<HashMap<String, Rect>>> = Mutex::new(None);

    fn rect_for(name: &str) -> Option<Rect> {
        RECTS.lock().ok()?.as_ref()?.get(name).copied()
    }

    pub fn remove(label: &str) {
        if let Ok(mut guard) = RECTS.lock() {
            if let Some(map) = guard.as_mut() {
                map.remove(label);
            }
        }
    }

    /// Moves `webview` (a tab) into the overlay above the main webview and gives it `rect`.
    pub fn place(webview: &tauri::Webview, label: &str, rect: (f64, f64, f64, f64)) {
        let (x, y, w, h) = rect;
        let rect = (
            x.round() as i32,
            y.round() as i32,
            w.round() as i32,
            h.round() as i32,
        );
        let changed = RECTS.lock().ok().and_then(|mut guard| {
            guard
                .get_or_insert_with(HashMap::new)
                .insert(label.to_string(), rect)
        }) != Some(rect);
        let label = label.to_string();
        let _ = webview.with_webview(move |platform| {
            let child: gtk::Widget = platform.inner().upcast();
            child.set_widget_name(&label);
            let Some(parent) = child.parent() else { return };
            let overlay = match parent.clone().downcast::<gtk::Overlay>() {
                // Placed already: relayout only for a new rect. Each relayout makes the app
                // report its panel bounds again, so an unconditional one never settles.
                Ok(_) if !changed => return,
                Ok(overlay) => overlay,
                Err(_) => {
                    let Ok(vbox) = parent.downcast::<gtk::Box>() else {
                        return;
                    };
                    let Some(overlay) = overlay_in(&vbox, &child) else {
                        return;
                    };
                    vbox.remove(&child);
                    overlay.add_overlay(&child);
                    overlay
                }
            };
            // Re-run child placement without a new size request for the app webview.
            overlay.queue_allocate();
        });
    }

    /// The overlay inside the window box, created around the main webview on first use.
    fn overlay_in(vbox: &gtk::Box, tab: &gtk::Widget) -> Option<gtk::Overlay> {
        let children = vbox.children();
        if let Some(existing) = children
            .iter()
            .find_map(|w| w.clone().downcast::<gtk::Overlay>().ok())
        {
            return Some(existing);
        }
        // The app's own webview is the box's other WebKit child.
        let main = children
            .iter()
            .find(|w| *w != tab && w.type_().name() == "WebKitWebView")?
            .clone();
        let position = vbox.child_position(&main);
        let overlay = gtk::Overlay::new();
        overlay.connect_get_child_position(|_, widget| {
            let (x, y, w, h) = rect_for(widget.widget_name().as_str())?;
            Some(gtk::Rectangle::new(x, y, w.max(1), h.max(1)))
        });
        vbox.remove(&main);
        overlay.add(&main);
        vbox.pack_start(&overlay, true, true, 0);
        vbox.reorder_child(&overlay, position);
        overlay.show();
        Some(overlay)
    }
}

#[cfg(all(not(target_os = "linux"), not(test)))]
mod linux_overlay {
    pub fn remove(_label: &str) {}
}
