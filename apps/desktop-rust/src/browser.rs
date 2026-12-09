// FILE: browser.rs
// Purpose: Hybrid In-app Browser manager & local RPC pipe server (`SAINT_BROWSER_HOST_PIPE_PATH`).
//          Implements Option 2.1 (Win/Mac/Linux), 2.2 (Hybrid Tauri Multi-Webview + DOM/CDP),
//          and 2.3 (No Cookie Import, No Password Vault, No `betterwright` dependency).
// Layer: Desktop Browser runtime & Agent automation host.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(not(test))]
use tauri::Manager;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

pub const MAX_BROWSER_PIPE_FRAME_BYTES: usize = 12 * 1024 * 1024;
pub const MAX_TAB_HISTORY_ENTRIES: usize = 100;
pub const MAX_CLOSED_BROWSER_THREAD_SESSIONS: usize = 32;
pub const MAX_RESIDENT_BROWSER_WEBVIEWS: usize = 6;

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
    usage_clock: AtomicU64,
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
            usage_clock: AtomicU64::new(0),
            pipe_path,
            capability,
        }
    }

    fn touch_tab(&self, tab_id: &str) {
        let tick = self.usage_clock.fetch_add(1, Ordering::Relaxed) + 1;
        if let Ok(mut guard) = self.tab_last_used.lock() {
            guard.insert(tab_id.to_string(), tick);
        }
    }

    fn forget_tab_usage(&self, tab_id: &str) {
        if let Ok(mut guard) = self.tab_last_used.lock() {
            guard.remove(tab_id);
        }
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
    pub fn sync_native_webviews(&self, _app: &tauri::AppHandle) {}

    #[cfg(not(test))]
    pub fn sync_native_webviews(&self, app: &tauri::AppHandle) {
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
                self.close_native_webview(app, &evict_tab_id);
                self.forget_tab_usage(&evict_tab_id);
            }
        }
    }

    #[cfg(test)]
    pub fn navigate_native_webview(&self, _app: &tauri::AppHandle, _tab_id: &str, _url: &str) {}

    #[cfg(not(test))]
    pub fn navigate_native_webview(&self, app: &tauri::AppHandle, tab_id: &str, url: &str) {
        let label = Self::webview_label_for_tab(tab_id);
        if let Some(webview) = app.get_webview(&label) {
            if url == "about:blank" {
                let _ = webview.hide();
            } else if let Ok(parsed) = url::Url::parse(url) {
                let _ = webview.navigate(parsed);
            }
        }
        self.sync_native_webviews(app);
    }

    #[cfg(test)]
    pub fn reload_native_webview(&self, _app: &tauri::AppHandle, _tab_id: &str) {}

    #[cfg(not(test))]
    pub fn reload_native_webview(&self, app: &tauri::AppHandle, tab_id: &str) {
        let label = Self::webview_label_for_tab(tab_id);
        if let Some(webview) = app.get_webview(&label) {
            self.touch_tab(tab_id);
            let _ = webview.eval("window.location.reload();");
        } else {
            self.sync_native_webviews(app);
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
    pub fn close_native_webview(&self, _app: &tauri::AppHandle, _tab_id: &str) {}

    #[cfg(not(test))]
    pub fn close_native_webview(&self, app: &tauri::AppHandle, tab_id: &str) {
        let label = Self::webview_label_for_tab(tab_id);
        if let Some(webview) = app.get_webview(&label) {
            let _ = webview.hide();
            let _ = webview.close();
        }
        linux_overlay::remove(&label);
    }

    pub fn execute_rpc_tool(
        &self,
        app_handle: Option<&tauri::AppHandle>,
        thread_id: &str,
        tool_name: &str,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let str_arg = |key: &str| {
            args.get(key)
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        };

        let next_state = match tool_name {
            "browser_open" => {
                let initial_url = str_arg("url").or_else(|| str_arg("initialUrl"));
                let had_tabs = !self.get_state(thread_id).tabs.is_empty();
                let state = self.open(BrowserOpenInput {
                    thread_id: thread_id.to_string(),
                    initial_url: initial_url.clone(),
                });
                if had_tabs {
                    if let (Some(app), Some(active_id), Some(raw_url)) = (
                        app_handle,
                        state.active_tab_id.as_deref(),
                        initial_url.as_deref(),
                    ) {
                        let normalized = Self::normalize_url(Some(raw_url));
                        self.navigate_native_webview(app, active_id, &normalized);
                    }
                }
                Some(state)
            }
            "browser_navigate" => {
                let url = str_arg("url").unwrap_or_else(|| "about:blank".to_string());
                let tab_id = str_arg("tabId").or_else(|| str_arg("tab_id"));
                let state = self.navigate(BrowserNavigateInput {
                    thread_id: thread_id.to_string(),
                    tab_id: tab_id.clone(),
                    url: url.clone(),
                });
                if let (Some(app), Some(active_id)) = (app_handle, state.active_tab_id.as_deref()) {
                    let target = tab_id.as_deref().unwrap_or(active_id);
                    let normalized = Self::normalize_url(Some(&url));
                    self.navigate_native_webview(app, target, &normalized);
                }
                Some(state)
            }
            "browser_back" | "browser_go_back" => {
                let current = self.get_state(thread_id);
                let tab_id = str_arg("tabId")
                    .or(current.active_tab_id)
                    .unwrap_or_default();
                let state = self.go_back(BrowserTabInput {
                    thread_id: thread_id.to_string(),
                    tab_id: tab_id.clone(),
                });
                if let (Some(app), Some(url)) = (app_handle, self.tab_url(thread_id, &tab_id)) {
                    self.navigate_native_webview(app, &tab_id, &url);
                }
                Some(state)
            }
            "browser_forward" | "browser_go_forward" => {
                let current = self.get_state(thread_id);
                let tab_id = str_arg("tabId")
                    .or(current.active_tab_id)
                    .unwrap_or_default();
                let state = self.go_forward(BrowserTabInput {
                    thread_id: thread_id.to_string(),
                    tab_id: tab_id.clone(),
                });
                if let (Some(app), Some(url)) = (app_handle, self.tab_url(thread_id, &tab_id)) {
                    self.navigate_native_webview(app, &tab_id, &url);
                }
                Some(state)
            }
            "browser_reload" => {
                let current = self.get_state(thread_id);
                if let (Some(app), Some(tab_id)) = (app_handle, current.active_tab_id.as_deref()) {
                    self.reload_native_webview(app, tab_id);
                }
                Some(current)
            }
            "browser_new_tab" => {
                let url = str_arg("url");
                let activate = args.get("activate").and_then(|v| v.as_bool());
                Some(self.new_tab(BrowserNewTabInput {
                    thread_id: thread_id.to_string(),
                    url,
                    activate,
                }))
            }
            "browser_select_tab" => {
                let tab_id = str_arg("tabId").unwrap_or_default();
                Some(self.select_tab(BrowserTabInput {
                    thread_id: thread_id.to_string(),
                    tab_id,
                }))
            }
            "browser_close_tab" => {
                let tab_id = str_arg("tabId").unwrap_or_default();
                if let Some(app) = app_handle {
                    self.close_native_webview(app, &tab_id);
                }
                Some(self.close_tab(BrowserTabInput {
                    thread_id: thread_id.to_string(),
                    tab_id,
                }))
            }
            "browser_close" => {
                if let Some(app) = app_handle {
                    for tab_id in self.tab_ids_for_thread(thread_id) {
                        self.close_native_webview(app, &tab_id);
                    }
                }
                Some(self.close(thread_id))
            }
            "browser_tabs" | "browser_snapshot" | "browser_wait" | "browser_evaluate"
            | "browser_click" | "browser_type" | "browser_press" | "browser_hover"
            | "browser_select" | "browser_scroll" | "browser_screenshot" => {
                Some(self.get_state(thread_id))
            }
            _ => Some(self.get_state(thread_id)),
        };

        let state = next_state.unwrap_or_else(|| self.get_state(thread_id));
        if let Some(app) = app_handle {
            if state.open {
                crate::emit_app_event(
                    app,
                    "desktop:browser-use-request-open-panel",
                    &serde_json::json!({ "threadId": thread_id }),
                );
            }
            crate::emit_app_event(app, "desktop:browser-state", &state);
            self.sync_native_webviews(app);
        }

        let active_tab = state
            .active_tab_id
            .as_ref()
            .and_then(|id| state.tabs.iter().find(|t| &t.id == id))
            .or_else(|| state.tabs.first());

        Ok(serde_json::json!({
            "ok": true,
            "threadId": state.thread_id,
            "open": state.open,
            "activeTabId": state.active_tab_id,
            "url": active_tab.map(|t| t.url.clone()).unwrap_or_else(|| "about:blank".to_string()),
            "title": active_tab.map(|t| t.title.clone()).unwrap_or_default(),
            "tabs": state.tabs,
        }))
    }

    pub fn handle_rpc_json_message(
        &self,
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
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32010,
                            "message": "Browser authorization denied",
                        }
                    })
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
                    return serde_json::to_string(&serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32010,
                            "message": "Browser authorization denied",
                        }
                    }))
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
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32010,
                            "message": "BrowserInputUnsupported",
                        }
                    })
                } else {
                    match self.execute_rpc_tool(app_handle, thread_id, tool_name, &arguments) {
                        Ok(result) => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": result,
                        }),
                        Err(err) => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32000,
                                "message": err,
                            }
                        }),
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
            #[cfg(target_os = "windows")]
            {
                use tokio::net::windows::named_pipe::ServerOptions;
                let mut first = true;
                loop {
                    let server = match ServerOptions::new()
                        .first_pipe_instance(first)
                        .create(&pipe_path)
                    {
                        Ok(s) => s,
                        Err(err) => {
                            eprintln!(
                                "[saint-desktop-rust] Failed to create browser pipe {pipe_path}: {err}"
                            );
                            break;
                        }
                    };
                    first = false;
                    if server.connect().await.is_err() {
                        continue;
                    }
                    let mgr = Arc::clone(&manager);
                    let app = app_handle.clone();
                    tokio::spawn(async move {
                        let _ = serve_pipe_stream(server, mgr, Some(app)).await;
                    });
                }
            }

            #[cfg(not(target_os = "windows"))]
            {
                if let Some(parent) = std::path::Path::new(&pipe_path).parent() {
                    let _ = std::fs::create_dir_all(parent);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(
                            parent,
                            std::fs::Permissions::from_mode(0o700),
                        );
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
                    let _ = std::fs::set_permissions(
                        &pipe_path,
                        std::fs::Permissions::from_mode(0o600),
                    );
                }
                while let Ok((stream, _)) = listener.accept().await {
                    let mgr = Arc::clone(&manager);
                    let app = app_handle.clone();
                    tokio::spawn(async move {
                        let _ = serve_pipe_stream(stream, mgr, Some(app)).await;
                    });
                }
            }
        });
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
        if let Some(resp_json) =
            manager.handle_rpc_json_message(app_handle.as_ref(), &mut session_id, &raw_json)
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

    #[test]
    fn handles_browser_host_rpc_get_info_and_execute_tool() {
        let manager = BrowserManager::new();
        let cap = manager.capability().to_string();
        let mut session_id = None;

        // Invalid capability is rejected
        let bad_info = manager
            .handle_rpc_json_message(
                None,
                &mut session_id,
                r#"{"jsonrpc":"2.0","id":1,"method":"getInfo","params":{"session_id":"s1","capability":"wrong"}}"#,
            )
            .unwrap();
        assert!(bad_info.contains("error"));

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
            .unwrap();
        assert!(unauth_resp.contains("Browser authorization denied"));

        // executeTool browser_open opens the tab for the thread
        let exec_resp = manager
            .handle_rpc_json_message(
                None,
                &mut session_id,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 3,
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
            .unwrap();
        assert!(exec_resp.contains("http://localhost:5733"));
        assert!(manager.get_state("thread-rpc-1").open);

        // Dangerous schemes normalize to about:blank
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

        // Over cap (8 resident, cap 6): evict 2 oldest non-active tabs -> tab-3 (ts 2), tab-6 (ts 3).
        let evicted = select_browser_webviews_to_evict(
            &resident,
            Some("tab-1"),
            &last_used,
            MAX_RESIDENT_BROWSER_WEBVIEWS,
        );
        assert_eq!(evicted, vec!["tab-3".to_string(), "tab-6".to_string()]);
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
