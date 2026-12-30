// FILE: browser.rs
// Purpose: Hybrid In-app Browser manager & local RPC pipe server (`SAINT_BROWSER_HOST_PIPE_PATH`).
//          Tabs are Tauri child webviews; `browser_page.rs` acts inside them. There is no
//          cookie import and no password vault.
// Layer: Desktop Browser runtime & Agent automation host.

use base64::Engine as _;
#[cfg(all(target_os = "linux", not(test)))]
use crate::browser_page::clean_dialog;
use crate::browser_page::{Go, LoadState, SentFile, TabPage, Uploads};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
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

fn now_rfc3339_utc() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

pub(crate) fn parse_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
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

pub(crate) fn truncate_utf8_bytes(raw: &str, max_bytes: usize) -> String {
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

/// What a page reports about itself. `None` leaves the tab's value alone.
#[derive(Default)]
pub(crate) struct PageChange<'a> {
    pub url: Option<&'a str>,
    pub title: Option<&'a str>,
    pub icon: Option<&'a str>,
    pub loading: Option<bool>,
}

fn is_page_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    ["http://", "https://", "saint-html-preview:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
}

/// `BrowserRelayRequest` of the contract, without its type.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserHostToolInput {
    request_id: String,
    thread_id: String,
    tool: String,
    arguments: serde_json::Value,
    #[serde(default)]
    files: Vec<SentFile>,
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

/// Each contract error this host reports: code, message, retryable, phase, and whether its
/// effect may have happened. The texts are `BrowserAutomationErrorMessages` of the contract.
type ErrorEntry = (&'static str, &'static str, bool, &'static str, bool);
const ERRORS: &[ErrorEntry] = &[
    ("BrowserAuthorizationDenied", "Browser authorization was denied.", false, "auth", false),
    ("BrowserHostUnavailable", "No browser host is available for this workspace.", true, "runtime", false),
    ("BrowserRuntimeDisconnected", "The browser runtime disconnected before a result was delivered.", true, "runtime", false),
    ("BrowserTabNotFound", "The requested browser tab was not found.", false, "routing", false),
    ("BrowserTabScopeViolation", "The requested browser tab is outside this thread's scope.", false, "routing", false),
    ("BrowserTimeout", "The browser operation timed out before a confirmed result was available.", true, "runtime", false),
    ("BrowserStaleReference", "The snapshot reference is stale.", true, "target", false),
    ("BrowserTargetNotFound", "No browser element matched the locator.", true, "target", false),
    ("BrowserTargetAmbiguous", "The locator matched more than one browser element. Use a unique locator.", false, "target", false),
    ("BrowserTargetNotVisible", "The matched browser element is not visible.", true, "target", false),
    ("BrowserTargetNotEnabled", "The matched browser element is disabled.", false, "target", false),
    ("BrowserTargetObscured", "The matched browser element is covered by another page element.", true, "target", false),
    ("BrowserTargetNotEditable", "The matched browser element is not editable.", false, "target", false),
    ("BrowserInvalidLocator", "The browser locator is invalid.", false, "target", false),
    ("BrowserInputUnsupported", "The requested browser input is unsupported. Use a supported browser action.", false, "input", false),
    ("BrowserInvalidArguments", "The tool arguments do not match the published input schema. No browser action ran. Correct the argument names, types and bounds before retrying; this does not mean form filling is unsupported.", false, "input", false),
    ("BrowserCredentialUseUnavailable", "Saved logins are metadata-only for agents. Password filling, generation and changes are unavailable. Ask the user to sign in manually or import a browser session through Saved logins. Never ask for passwords in chat.", false, "input", false),
    ("BrowserNavigationBlocked", "Browser navigation was rejected: browser tools accept only http/https URLs (localhost is allowed) or a resolvable annotationId. The user can open local HTML files from the integrated browser's address bar.", false, "navigation", false),
    ("BrowserNavigationFailed", "Browser navigation failed before a confirmed result was available.", true, "navigation", true),
    ("BrowserDownloadApprovalRequired", "The browser download requires explicit approval.", false, "navigation", false),
    ("BrowserEvaluationFailed", "Browser evaluation failed before a confirmed result was available. Inspect the current page and isolate the failing operation in a focused call; do not repeat unchanged calls. This error does not establish that input or sign-in buttons are blocked.", false, "evaluate", true),
    ("BrowserScriptApiUnavailable", "The script used an unavailable browser API/global. Use page.getByRole(...), page.getByLabel(...), page.url(), and page.evaluate(() => ...) for document/window access. Use global snapshot(), not page.snapshot(). Wait with locator.waitFor or page.waitForURL, not bare waitForTimeout. Earlier actions may have completed; inspect their result before correcting the script. This is not a password-access error.", false, "evaluate", true),
    ("BrowserEvaluationResultTooLarge", "The browser evaluation result exceeds the safe response limit.", false, "evaluate", true),
    ("BrowserScreenshotTooLarge", "The browser screenshot exceeds the safe response limit.", false, "snapshot", false),
    ("BrowserUploadPathOutsideWorkspace", "The requested upload file resolves outside the active workspace.", false, "input", false),
    ("BrowserUploadWorkspaceUnavailable", "No canonical workspace is available for browser file upload.", false, "input", false),
    ("BrowserUploadFileUnsupported", "The requested upload path is not a supported regular workspace file.", false, "input", false),
    ("BrowserInterruptedByHuman", "The browser operation was interrupted by human control.", true, "runtime", false),
    ("BrowserMalformedResponse", "Browser automation failed due to an internal error.", false, "runtime", true),
];

/// Errors whose retryability, phase, and effect the contract fixes.
const FIXED_ERRORS: &[&str] = &[
    "BrowserTargetAmbiguous",
    "BrowserTargetNotEnabled",
    "BrowserTargetObscured",
    "BrowserInputUnsupported",
    "BrowserInvalidArguments",
    "BrowserScreenshotTooLarge",
    "BrowserUploadPathOutsideWorkspace",
    "BrowserUploadWorkspaceUnavailable",
    "BrowserUploadFileUnsupported",
];

impl BrowserRpcError {
    /// The contract error named `code`; an unknown one is an internal error.
    pub(crate) fn of(code: &str) -> Self {
        let entry = ERRORS
            .iter()
            .find(|entry| entry.0 == code)
            .unwrap_or(&ERRORS[ERRORS.len() - 1]);
        Self {
            code: entry.0,
            message: entry.1,
            retryable: entry.2,
            phase: entry.3,
            effect_may_have_committed: entry.4,
            tab_id: None,
        }
    }

    /// The error in the phase it happened in, unless the contract fixes that.
    pub(crate) fn contextual(code: &str, phase: &'static str, committed: bool) -> Self {
        let mut error = Self::of(code);
        if !FIXED_ERRORS.contains(&error.code) {
            error.phase = phase;
            error.effect_may_have_committed = committed;
        }
        error
    }

    pub(crate) fn at(mut self, tab_id: &str) -> Self {
        self.tab_id = Some(tab_id.to_string());
        self
    }

    pub(crate) fn known_code(code: &str) -> Option<&'static str> {
        ERRORS
            .iter()
            .map(|entry| entry.0)
            .find(|known| *known == code)
    }

    fn tab_not_found(tab_id: Option<String>) -> Self {
        Self {
            tab_id,
            ..Self::of("BrowserTabNotFound")
        }
    }

    fn tab_scope_violation(tab_id: String) -> Self {
        Self::of("BrowserTabScopeViolation").at(&tab_id)
    }

    /// The error as the contract's `BrowserAutomationError`.
    fn to_contract(&self) -> serde_json::Value {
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
        inner
    }

    fn to_json_rpc_error(&self, id: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32001,
                "message": self.message,
                "data": {
                    "type": "saint_browser_error",
                    "version": 1,
                    "error": self.to_contract(),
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

/// The commands and messages belong to the app window's coordinator and the page's script
/// (`src-bridge/browserAnnotations`), which check them.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAnnotationsExchangeInput {
    pub thread_id: String,
    pub tab_id: String,
    pub commands: Vec<serde_json::Value>,
    pub interactive: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAnnotationsRememberInput {
    pub thread_id: String,
    pub tab_id: String,
    pub live_url: String,
    pub annotation_ids: Vec<String>,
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
    /// The page is shown as a small picture (`capture_preview`) instead of itself.
    preview: bool,
    /// The panel's size when it last showed the page.
    panel_size: Option<(f64, f64)>,
    page_zoom_factor: Option<f64>,
    history: HashMap<String, (Vec<String>, usize)>,
    /// Tabs navigating because Saint asked them to, so where they arrive replaces the entry.
    navigating: HashSet<String>,
}

impl ThreadSession {
    fn new(thread_id: &str) -> Self {
        Self {
            state: BrowserManager::empty_state(thread_id),
            bounds: None,
            occluded: false,
            preview: false,
            panel_size: None,
            page_zoom_factor: None,
            history: HashMap::new(),
            navigating: HashSet::new(),
        }
    }
}

/// How an annotation names the document it was made on.
fn document_key(url: &str) -> String {
    use sha2::{Digest as _, Sha256};
    format!("sha256:{:x}", Sha256::digest(url.as_bytes()))
}

/// What happened in a tab that the page itself cannot keep across a navigation.
#[derive(Default)]
pub(crate) struct PageEvents {
    /// Contract code of a load that failed, until a waiting tool takes it.
    pub failure: Option<&'static str>,
    /// The current tool call clicked or typed something that can start a download.
    pub acted: bool,
    pub logs: VecDeque<serde_json::Value>,
    pub dropped: u64,
    pub dialogs: Vec<serde_json::Value>,
    /// The size an agent gave the page, kept until the user navigates it.
    viewport: Option<(f64, f64)>,
    /// When an agent last used the tab. Such a tab stays alive while nobody looks at it.
    agent_used: Option<Instant>,
    /// One task empties the page's log buffer while an agent uses the tab.
    collecting: bool,
    /// When the user was last seen picking elements to annotate.
    annotating: Option<Instant>,
}

/// The page an annotation was made on, so that an agent can go back to it.
struct AnnotatedPage {
    annotation_id: String,
    thread_id: String,
    tab_id: String,
    url: String,
}

const MAX_ANNOTATED_PAGES: usize = 1_024;
/// The app window asks a page it annotates several times a second.
const ANNOTATING_IDLE: Duration = Duration::from_secs(3);

const MAX_TAB_LOGS: usize = 1_000;
/// A tab an agent has not touched for this long is an ordinary tab again.
const AGENT_TAB_IDLE: Duration = Duration::from_secs(300);
#[cfg(not(test))]
const PARKED_X: f64 = -10_000.0;
/// The page size of a tab without a panel.
#[cfg(not(test))]
const PARKED_VIEWPORT: (f64, f64) = (1_280.0, 800.0);

impl PageEvents {
    pub(crate) fn add_logs(&mut self, entries: impl Iterator<Item = serde_json::Value>) {
        for entry in entries {
            if self.logs.len() >= MAX_TAB_LOGS {
                self.logs.pop_front();
                self.dropped += 1;
            }
            self.logs.push_back(entry);
        }
    }

    fn agent_active(&self) -> bool {
        self.agent_used
            .is_some_and(|at| at.elapsed() < AGENT_TAB_IDLE)
    }
}

/// A change to a tab's native webview.
#[cfg_attr(test, allow(dead_code))] // Unit tests have no webview to change.
pub(crate) enum NativeStep {
    Show,
    Navigate(String),
    Reload { ignore_cache: bool },
    Close,
}

pub struct BrowserManager {
    threads: Mutex<HashMap<String, ThreadSession>>,
    visible_thread_id: Mutex<Option<String>>,
    tab_last_used: Mutex<HashMap<String, u64>>,
    tab_started_at: Mutex<HashMap<String, String>>,
    page_events: Mutex<HashMap<String, PageEvents>>,
    /// One agent tool at a time per tab.
    tab_turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    annotated_pages: Mutex<VecDeque<AnnotatedPage>>,
    /// Running tool calls of agents on connected hosts, by request id.
    host_tools: Mutex<HashMap<String, tokio::sync::oneshot::Sender<()>>>,
    annotation_key: String,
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
            page_events: Mutex::new(HashMap::new()),
            tab_turns: Mutex::new(HashMap::new()),
            annotated_pages: Mutex::new(VecDeque::new()),
            host_tools: Mutex::new(HashMap::new()),
            annotation_key: Uuid::new_v4().simple().to_string(),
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
        if let Ok(mut events) = self.page_events.lock() {
            events.remove(tab_id);
        }
        if let Ok(mut turns) = self.tab_turns.lock() {
            turns.remove(tab_id);
        }
    }

    pub(crate) fn page_events<T>(
        &self,
        tab_id: &str,
        use_events: impl FnOnce(&mut PageEvents) -> T,
    ) -> T {
        let mut events = self.page_events.lock().unwrap_or_else(|e| e.into_inner());
        use_events(events.entry(tab_id.to_string()).or_default())
    }

    /// Whether an agent used the tab lately, without creating records for the others.
    fn agent_active(&self, tab_id: &str) -> bool {
        let events = self.page_events.lock().unwrap_or_else(|e| e.into_inner());
        events.get(tab_id).is_some_and(PageEvents::agent_active)
    }

    /// Whether what the page asks for now is an agent's doing: one of its tools is running, or
    /// nobody but the agent can see the tab.
    #[cfg(not(test))]
    fn agent_drives(&self, tab_id: &str) -> bool {
        let running = {
            let turns = self.tab_turns.lock().unwrap_or_else(|e| e.into_inner());
            turns
                .get(tab_id)
                .is_some_and(|turn| turn.try_lock().is_err())
        };
        let seen = || {
            self.panel_placement()
                .is_some_and(|(visible, ..)| visible == tab_id)
        };
        self.agent_active(tab_id) && (running || !seen())
    }

    /// Carries annotation commands to a tab's page and its messages back. `None`: no page.
    pub async fn exchange_annotations(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        input: BrowserAnnotationsExchangeInput,
    ) -> Option<serde_json::Value> {
        if self.thread_of_tab(&input.tab_id).as_deref() != Some(input.thread_id.as_str()) {
            return None;
        }
        if input.interactive {
            self.page_events(&input.tab_id, |events| {
                events.annotating = Some(Instant::now())
            });
        }
        let page = TabPage {
            manager: self,
            app,
            tab_id: &input.tab_id,
            deadline: Instant::now() + Duration::from_secs(2),
        };
        let commands = serde_json::Value::Array(input.commands);
        let (url, messages) = page.annotate(&self.annotation_key, &commands).await?;
        Some(serde_json::json!({
            "identityKey": document_key(url.split('#').next().unwrap_or(&url)),
            "liveKey": document_key(&url),
            "liveUrl": url,
            "messages": messages.as_array()?,
        }))
    }

    pub fn remember_annotations(&self, input: BrowserAnnotationsRememberInput) {
        if !is_page_url(&input.live_url) {
            return;
        }
        let mut pages = self
            .annotated_pages
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for annotation_id in input.annotation_ids {
            pages.retain(|page| page.annotation_id != annotation_id);
            if pages.len() >= MAX_ANNOTATED_PAGES {
                pages.pop_front();
            }
            pages.push_back(AnnotatedPage {
                annotation_id,
                thread_id: input.thread_id.clone(),
                tab_id: input.tab_id.clone(),
                url: input.live_url.clone(),
            });
        }
    }

    /// The tab and exact address of an annotation this thread made.
    fn annotated_page(&self, thread_id: &str, annotation_id: &str) -> Option<(String, String)> {
        let pages = self
            .annotated_pages
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let page = pages
            .iter()
            .find(|page| page.annotation_id == annotation_id && page.thread_id == thread_id)?;
        Some((page.tab_id.clone(), page.url.clone()))
    }

    /// While the user picks elements on one of the thread's pages, agents keep their hands off.
    fn user_annotates(&self, thread_id: &str) -> bool {
        let tabs = self.get_state(thread_id).tabs;
        let events = self.page_events.lock().unwrap_or_else(|e| e.into_inner());
        tabs.iter().any(|tab| {
            let seen = events.get(&tab.id).and_then(|events| events.annotating);
            seen.is_some_and(|at| at.elapsed() < ANNOTATING_IDLE)
        })
    }

    #[cfg(not(test))]
    fn viewport_of(&self, tab_id: &str) -> Option<(f64, f64)> {
        let events = self.page_events.lock().unwrap_or_else(|e| e.into_inner());
        events.get(tab_id)?.viewport
    }

    fn thread_of_tab(&self, tab_id: &str) -> Option<String> {
        let guard = self.threads.lock().ok()?;
        guard
            .iter()
            .find(|(_, session)| session.state.tabs.iter().any(|t| t.id == tab_id))
            .map(|(thread_id, _)| thread_id.clone())
    }

    /// Records the navigation of a script's `page.goto` and returns the address to load.
    pub(crate) fn begin_navigation(
        &self,
        tab_id: &str,
        url: &str,
    ) -> Result<String, BrowserRpcError> {
        if url.trim().is_empty() || is_disallowed_tool_url_scheme(url) {
            return Err(BrowserRpcError::of("BrowserNavigationBlocked"));
        }
        let thread_id = self
            .thread_of_tab(tab_id)
            .ok_or_else(|| BrowserRpcError::tab_not_found(None))?;
        self.navigate(BrowserNavigateInput {
            thread_id,
            tab_id: Some(tab_id.to_string()),
            url: url.to_string(),
        });
        Ok(Self::normalize_url(Some(url)))
    }

    /// Moves the tab's history and returns the address there, or `None` at its end.
    pub(crate) fn step_tab_history(&self, tab_id: &str, delta: isize) -> Option<String> {
        let thread_id = self.thread_of_tab(tab_id)?;
        let before = self.history_index(&thread_id, tab_id);
        self.step_history(
            BrowserTabInput {
                thread_id: thread_id.clone(),
                tab_id: tab_id.to_string(),
            },
            delta,
        );
        (self.history_index(&thread_id, tab_id) != before)
            .then(|| self.tab_url(&thread_id, tab_id))
            .flatten()
    }

    fn history_index(&self, thread_id: &str, tab_id: &str) -> Option<usize> {
        let guard = self.threads.lock().ok()?;
        guard.get(thread_id)?.history.get(tab_id).map(|(_, at)| *at)
    }

    /// Takes over where the page really is: the user follows links and pages redirect.
    /// Returns the thread's state when something changed.
    pub(crate) fn page_changed(
        &self,
        tab_id: &str,
        change: PageChange<'_>,
    ) -> Option<ThreadBrowserState> {
        let mut guard = self.threads.lock().ok()?;
        let session = guard
            .values_mut()
            .find(|s| s.state.tabs.iter().any(|t| t.id == tab_id))?;
        let ThreadSession {
            state,
            history,
            navigating,
            ..
        } = session;
        let tab = state.tabs.iter_mut().find(|t| t.id == tab_id)?;
        let before = tab.clone();
        if let Some(url) = change.url.filter(|url| is_page_url(url)) {
            let (urls, at) = history
                .entry(tab_id.to_string())
                .or_insert_with(|| (vec![url.to_string()], 0));
            if urls.get(*at).map(String::as_str) != Some(url) {
                let entry_was_blank = urls.get(*at).is_some_and(|u| u == "about:blank");
                if navigating.contains(tab_id) || entry_was_blank {
                    urls[*at] = url.to_string();
                } else {
                    urls.truncate(*at + 1);
                    urls.push(url.to_string());
                    if urls.len() > MAX_TAB_HISTORY_ENTRIES {
                        urls.remove(0);
                    }
                    *at = urls.len() - 1;
                }
            }
            tab.can_go_back = *at > 0;
            tab.can_go_forward = *at + 1 < urls.len();
            if tab.url != url {
                tab.url = url.to_string();
                tab.title = Self::default_title_for_url(url);
                tab.favicon_url = None;
            }
            tab.last_committed_url = Some(url.to_string());
        }
        if let Some(loading) = change.loading {
            tab.is_loading = loading;
            if !loading {
                navigating.remove(tab_id);
            }
        }
        if let Some(title) = change.title.map(str::trim).filter(|t| !t.is_empty()) {
            tab.title = truncate_utf8_bytes(title, 2_048);
        }
        if let Some(icon) = change.icon {
            tab.favicon_url = Some(truncate_utf8_bytes(icon, 8_192));
        }
        if *tab == before {
            return None;
        }
        state.version += 1;
        Some(state.clone())
    }

    fn tab_started_at(&self, tab_id: &str) -> String {
        self.tab_started_at
            .lock()
            .ok()
            .and_then(|g| g.get(tab_id).cloned())
            .unwrap_or_else(now_rfc3339_utc)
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
        self.page_changed(
            tab_id,
            PageChange {
                url: Some(live_url.trim()),
                ..PageChange::default()
            },
        );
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
            .or_insert_with(|| ThreadSession::new(&input.thread_id));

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
                    entry.navigating.insert(active_id.clone());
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
                entry.occluded = false;
                entry.preview = false;
            }
        }
    }

    pub fn set_panel_bounds(&self, input: BrowserSetPanelBoundsInput) {
        if let Ok(mut guard) = self.threads.lock() {
            let entry = guard
                .entry(input.thread_id.clone())
                .or_insert_with(|| ThreadSession::new(&input.thread_id));
            entry.bounds = input.bounds;
            entry.occluded = input.occluded.unwrap_or(false);
            entry.preview = input.preview.unwrap_or(false);
            if let Some(bounds) = input.bounds.filter(|_| !entry.preview) {
                entry.panel_size = Some((bounds.width, bounds.height));
            }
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
            .or_insert_with(|| ThreadSession::new(&input.thread_id));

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
                entry.navigating.insert(tab_id.clone());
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
            .or_insert_with(|| ThreadSession::new(&input.thread_id));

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
        entry.navigating.remove(&input.tab_id);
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
                entry.navigating.insert(input.tab_id.clone());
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

    pub fn webview_label_for_tab(tab_id: &str) -> String {
        format!("browser-tab-{tab_id}")
    }

    #[cfg(test)]
    pub fn sync_native_webviews(self: &Arc<Self>, _app: &tauri::AppHandle) {}

    #[cfg(not(test))]
    pub fn sync_native_webviews(self: &Arc<Self>, app: &tauri::AppHandle) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.sync_native_webviews_locked(app);
    }

    /// The tab the visible panel shows only as a picture: its page must keep running.
    fn pictured_tab(&self) -> Option<String> {
        let thread_id = self.visible_thread_id.lock().ok()?.clone()?;
        let guard = self.threads.lock().ok()?;
        let session = guard.get(&thread_id)?;
        let pictured = session.state.open && (session.preview || session.occluded);
        let active_id = session.state.active_tab_id.as_ref().filter(|_| pictured)?;
        let tab = session.state.tabs.iter().find(|t| &t.id == active_id)?;
        (!tab.url.is_empty() && tab.url != "about:blank").then(|| tab.id.clone())
    }

    /// The tab in the visible panel, and where its page goes: position, size, and zoom.
    #[cfg(not(test))]
    fn panel_placement(&self) -> Option<(String, String, BrowserPanelBounds, f64)> {
        let thread_id = self.visible_thread_id.lock().ok()?.clone()?;
        let guard = self.threads.lock().ok()?;
        let session = guard.get(&thread_id)?;
        if !session.state.open || session.occluded || session.preview {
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
        let page_zoom = session
            .page_zoom_factor
            .filter(|z| z.is_finite() && *z > 0.1)
            .unwrap_or(1.0);
        let (id, url) = (tab.id.clone(), tab.url.clone());
        drop(guard);
        let Some((width, height)) = self.viewport_of(&id) else {
            return Some((id, url, bounds, page_zoom));
        };
        // The size an agent asked for, scaled down when the panel is smaller.
        let fit = (bounds.width / width).min(bounds.height / height).min(1.0);
        let placed = BrowserPanelBounds {
            width: width * fit,
            height: height * fit,
            ..bounds
        };
        Some((id, url, placed, fit))
    }

    #[cfg(not(test))]
    fn sync_native_webviews_locked(self: &Arc<Self>, app: &tauri::AppHandle) {
        let placement = self.panel_placement();
        let visible = placement.as_ref().map(|(id, ..)| id.clone());
        let pictured = self.pictured_tab();

        for (label, webview) in app.webviews() {
            let Some(tab_id) = label.strip_prefix("browser-tab-") else {
                continue;
            };
            if visible.as_deref() == Some(tab_id) {
                continue;
            }
            if self.agent_active(tab_id) || pictured.as_deref() == Some(tab_id) {
                self.park(&webview, tab_id);
            } else {
                let _ = webview.hide();
            }
        }
        if let Some(tab_id) = &pictured {
            self.create_parked_webview(app, tab_id);
        }

        if let Some((tab_id, url, bounds, zoom)) = &placement {
            let label = Self::webview_label_for_tab(tab_id);
            let webview = app
                .get_webview(&label)
                .or_else(|| self.create_webview(app, tab_id, url, bounds));
            if let Some(webview) = webview {
                let _ = webview.set_position(tauri::LogicalPosition::new(bounds.x, bounds.y));
                let _ = webview.set_size(tauri::LogicalSize::new(bounds.width, bounds.height));
                #[cfg(target_os = "linux")]
                linux_overlay::place(
                    &webview,
                    &label,
                    (bounds.x, bounds.y, bounds.width, bounds.height),
                );
                let _ = webview.set_zoom(*zoom);
                let _ = webview.show();
                self.touch_tab(tab_id);
            }
        }
        self.evict_webviews(app, visible.as_deref().or(pictured.as_deref()));
    }

    /// The size an agent set, or the panel's, so that covering a page does not lay it out again.
    #[cfg(not(test))]
    fn parked_size(&self, tab_id: &str) -> (f64, f64) {
        self.viewport_of(tab_id)
            .or_else(|| {
                let thread_id = self.thread_of_tab(tab_id)?;
                self.threads.lock().ok()?.get(&thread_id)?.panel_size
            })
            .unwrap_or(PARKED_VIEWPORT)
    }

    /// Keeps a tab's page running at its size beside the window, where the user neither sees nor
    /// clicks it. It stays mapped: WebKit stops timers and snapshots of an unmapped page.
    #[cfg(not(test))]
    fn park(&self, webview: &tauri::Webview, tab_id: &str) {
        let (width, height) = self.parked_size(tab_id);
        let _ = webview.set_size(tauri::LogicalSize::new(width, height));
        let _ = webview.set_zoom(1.0);
        #[cfg(target_os = "linux")]
        linux_overlay::place(
            webview,
            &Self::webview_label_for_tab(tab_id),
            (PARKED_X, 0.0, width, height),
        );
        #[cfg(not(target_os = "linux"))]
        let _ = webview.set_position(tauri::LogicalPosition::new(PARKED_X, 0.0));
        let _ = webview.show();
    }

    #[cfg(not(test))]
    fn create_webview(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        tab_id: &str,
        url: &str,
        bounds: &BrowserPanelBounds,
    ) -> Option<tauri::Webview> {
        let window = app.get_window("main")?;
        let address = tauri::WebviewUrl::External(url::Url::parse(url).ok()?);
        let label = Self::webview_label_for_tab(tab_id);
        let events = |tab_id: &str| (Arc::clone(self), tab_id.to_string());
        let (loads, load_tab) = events(tab_id);
        let (titles, title_tab) = events(tab_id);
        let (popups, popup_tab) = events(tab_id);
        let (downloads, download_tab) = events(tab_id);
        let popup_app = app.clone();
        let builder = tauri::webview::WebviewBuilder::new(&label, address)
            .initialization_script(crate::browser_page::PAGE_RUNTIME)
            .initialization_script(crate::browser_page::annotation_script(&self.annotation_key))
            // The page was made for the agent; the user keeps typing where they were.
            .focused(!self.agent_active(tab_id))
            .on_page_load(move |webview, payload| {
                let loading = payload.event() == tauri::webview::PageLoadEvent::Started;
                let url = payload.url().to_string();
                let change = PageChange {
                    url: Some(&url),
                    loading: Some(loading),
                    ..PageChange::default()
                };
                if let Some(state) = loads.page_changed(&load_tab, change) {
                    announce(webview.app_handle(), state);
                }
                if !loading {
                    loads.read_page_details(webview.app_handle(), &load_tab);
                }
            })
            .on_document_title_changed(move |webview, title| {
                let change = PageChange {
                    title: Some(&title),
                    ..PageChange::default()
                };
                if let Some(state) = titles.page_changed(&title_tab, change) {
                    announce(webview.app_handle(), state);
                }
                // A page that swaps its content without loading changes its title too.
                titles.read_page_details(webview.app_handle(), &title_tab);
            })
            .on_new_window(move |url, _features| {
                popups.open_popup(&popup_app, &popup_tab, url.as_str());
                tauri::webview::NewWindowResponse::Deny
            })
            .on_download(move |_webview, event| match event {
                tauri::webview::DownloadEvent::Requested { destination, .. } => {
                    // An agent's download would write a file nobody approved.
                    if downloads.agent_drives(&download_tab) {
                        downloads.page_events(&download_tab, |events| {
                            events.failure = Some("BrowserDownloadApprovalRequired");
                        });
                        return false;
                    }
                    crate::sanitize_webview_download_destination(destination)
                }
                _ => true,
            });
        let created = window
            .add_child(
                builder,
                tauri::LogicalPosition::new(bounds.x, bounds.y),
                tauri::LogicalSize::new(bounds.width, bounds.height),
            )
            .ok()?;
        #[cfg(target_os = "linux")]
        self.watch_linux_page(&created, tab_id);
        Some(created)
    }

    /// Failed loads and the dialogs of a page that is still loading, which the page runtime
    /// cannot see.
    #[cfg(all(target_os = "linux", not(test)))]
    fn watch_linux_page(self: &Arc<Self>, webview: &tauri::Webview, tab_id: &str) {
        use webkit2gtk::glib::{ObjectExt as _, ToValue as _};
        use webkit2gtk::{ScriptDialogType, WebViewExt as _};
        let (manager, tab_id) = (Arc::clone(self), tab_id.to_string());
        let _ = webview.with_webview(move |platform| {
            let view = platform.inner();
            manager.watch_linux_downloads(&view, &tab_id);
            let (failures, failed_tab) = (Arc::clone(&manager), tab_id.clone());
            view.connect_load_failed(move |_, _, _, error| {
                // A load the page or the user replaced is not a failed one, and a load that
                // became a download is reported by the download.
                let replaced = error.matches(webkit2gtk::NetworkError::Cancelled)
                    || error.matches(webkit2gtk::PolicyError::FrameLoadInterruptedByPolicyChange);
                if !replaced {
                    failures.page_events(&failed_tab, |events| {
                        events.failure = Some("BrowserNavigationFailed");
                    });
                }
                false
            });
            view.connect_local("script-dialog", false, move |values| {
                let dialog = values.get(1)?.get::<webkit2gtk::ScriptDialog>().ok()?;
                if !manager.agent_drives(&tab_id) {
                    return Some(false.to_value());
                }
                let kind = match dialog.dialog_type() {
                    ScriptDialogType::Alert => "alert",
                    ScriptDialogType::Confirm => "confirm",
                    ScriptDialogType::Prompt => "prompt",
                    _ => "beforeunload",
                };
                let seen = serde_json::json!({
                    "kind": kind,
                    "message": dialog.message().map(|m| m.to_string()),
                    "openedAt": now_rfc3339_utc(),
                });
                manager.page_events(&tab_id, |events| {
                    if events.dialogs.len() < 20 {
                        events.dialogs.extend(clean_dialog(&seen));
                    }
                });
                // Leaving a page is what the agent asked for.
                if kind == "beforeunload" {
                    dialog.confirm_set_confirmed(true);
                }
                Some(true.to_value())
            });
        });
    }

    /// Stops the downloads an agent causes. Every web view of the app shares one context, where
    /// the main window's download handler answers first, so the tab's own is never asked.
    #[cfg(all(target_os = "linux", not(test)))]
    fn watch_linux_downloads(self: &Arc<Self>, view: &webkit2gtk::WebView, tab_id: &str) {
        use webkit2gtk::glib::ObjectExt as _;
        use webkit2gtk::{DownloadExt as _, WebContextExt as _, WebViewExt as _};
        let Some(context) = view.context() else {
            return;
        };
        let (manager, tab_id, mine) = (Arc::clone(self), tab_id.to_string(), view.downgrade());
        let handler = context.connect_download_started(move |_, download| {
            let from = download.web_view();
            if from.is_some() && from == mine.upgrade() && manager.agent_drives(&tab_id) {
                manager.page_events(&tab_id, |events| {
                    events.failure = Some("BrowserDownloadApprovalRequired");
                });
                download.cancel();
            }
        });
        let handler = Mutex::new(Some(handler));
        gtk::prelude::WidgetExt::connect_destroy(view, move |_| {
            if let Some(handler) = handler.lock().ok().and_then(|mut slot| slot.take()) {
                context.disconnect(handler);
            }
        });
    }

    /// Opens the target of `window.open` or a new-window link as a tab of the same thread.
    #[cfg(not(test))]
    fn open_popup(self: &Arc<Self>, app: &tauri::AppHandle, opener: &str, url: &str) {
        let Some(thread_id) = self.thread_of_tab(opener).filter(|_| is_page_url(url)) else {
            return;
        };
        self.new_tab(BrowserNewTabInput {
            thread_id: thread_id.clone(),
            url: Some(url.to_string()),
            activate: Some(true),
        });
        let state = {
            let Ok(mut guard) = self.threads.lock() else {
                return;
            };
            let Some(session) = guard.get_mut(&thread_id) else {
                return;
            };
            if let Some(tab) = session.state.tabs.last_mut() {
                tab.opener_tab_id = Some(opener.to_string());
            }
            session.state.clone()
        };
        if self.agent_active(opener) {
            if let Some(tab) = state.tabs.last() {
                self.page_events(&tab.id, |events| events.agent_used = Some(Instant::now()));
            }
        }
        announce(app, state);
        let (manager, app) = (Arc::clone(self), app.clone());
        tauri::async_runtime::spawn_blocking(move || manager.sync_native_webviews(&app));
    }

    /// Asks the page for its address, title, and icon.
    #[cfg(not(test))]
    fn read_page_details(self: &Arc<Self>, app: &tauri::AppHandle, tab_id: &str) {
        let (manager, app, tab_id) = (Arc::clone(self), app.clone(), tab_id.to_string());
        tauri::async_runtime::spawn(async move {
            let page = TabPage {
                manager: &manager,
                app: &app,
                tab_id: &tab_id,
                deadline: Instant::now() + Duration::from_secs(3),
            };
            let Ok(details) = page.details().await else {
                return;
            };
            let change = PageChange {
                url: details["url"].as_str(),
                title: details["title"].as_str(),
                icon: details["icon"].as_str().filter(|icon| is_page_url(icon)),
                loading: None,
            };
            if let Some(state) = manager.page_changed(&tab_id, change) {
                announce(&app, state);
            }
        });
    }

    /// Closes the least recently used hidden pages, so that memory stays bounded. A page an
    /// agent works in is not one of them.
    #[cfg(not(test))]
    fn evict_webviews(self: &Arc<Self>, app: &tauri::AppHandle, visible: Option<&str>) {
        let resident: Vec<String> = app
            .webviews()
            .keys()
            .filter_map(|label| label.strip_prefix("browser-tab-"))
            .filter(|tab_id| !self.agent_active(tab_id))
            .map(str::to_string)
            .collect();
        if resident.len() <= MAX_RESIDENT_BROWSER_WEBVIEWS {
            return;
        }
        let used = self
            .tab_last_used
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        for tab_id in select_browser_webviews_to_evict(
            &resident,
            visible,
            &used,
            MAX_RESIDENT_BROWSER_WEBVIEWS,
        ) {
            if let Some(webview) = app.get_webview(&Self::webview_label_for_tab(&tab_id)) {
                if let Ok(live_url) = webview.url() {
                    self.update_tab_url_from_webview(&tab_id, live_url.as_str());
                }
            }
            self.close_native_webview_locked(app, &tab_id);
        }
    }

    #[cfg(test)]
    pub(crate) async fn native_step(
        self: &Arc<Self>,
        _app: &tauri::AppHandle,
        _tab_id: &str,
        _step: NativeStep,
    ) {
    }

    /// Changes a tab's webview for an agent, which may be working in a thread nobody has
    /// open: the page then runs parked. Runs off the main thread, see `native_webview_lock`.
    #[cfg(not(test))]
    pub(crate) async fn native_step(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        tab_id: &str,
        step: NativeStep,
    ) {
        let (manager, app, tab_id) = (Arc::clone(self), app.clone(), tab_id.to_string());
        let _ = tauri::async_runtime::spawn_blocking(move || match step {
            NativeStep::Close => {
                manager.close_native_webview(&app, &tab_id);
                manager.sync_native_webviews(&app);
            }
            NativeStep::Show => manager.show_for_agent(&app, &tab_id),
            NativeStep::Navigate(url) => {
                if app
                    .get_webview(&Self::webview_label_for_tab(&tab_id))
                    .is_some()
                {
                    manager.navigate_native_webview(&app, &tab_id, &url);
                } else {
                    manager.show_for_agent(&app, &tab_id);
                }
            }
            NativeStep::Reload { ignore_cache } => {
                if app
                    .get_webview(&Self::webview_label_for_tab(&tab_id))
                    .is_some()
                {
                    manager.reload_native_webview(&app, &tab_id, ignore_cache);
                } else {
                    manager.show_for_agent(&app, &tab_id);
                }
            }
        })
        .await;
    }

    #[cfg(not(test))]
    fn show_for_agent(self: &Arc<Self>, app: &tauri::AppHandle, tab_id: &str) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.sync_native_webviews_locked(app);
        self.create_parked_webview(app, tab_id);
    }

    #[cfg(not(test))]
    fn create_parked_webview(self: &Arc<Self>, app: &tauri::AppHandle, tab_id: &str) {
        if app
            .get_webview(&Self::webview_label_for_tab(tab_id))
            .is_some()
        {
            return;
        }
        let url = self
            .thread_of_tab(tab_id)
            .and_then(|thread_id| self.tab_url(&thread_id, tab_id));
        let (width, height) = self.parked_size(tab_id);
        let bounds = BrowserPanelBounds {
            x: 0.0,
            y: 0.0,
            width,
            height,
        };
        if let Some(webview) = url.and_then(|url| self.create_webview(app, tab_id, &url, &bounds)) {
            self.park(&webview, tab_id);
            self.touch_tab(tab_id);
        }
    }

    #[cfg(test)]
    pub fn navigate_native_webview(
        self: &Arc<Self>,
        _app: &tauri::AppHandle,
        _tab_id: &str,
        _url: &str,
    ) {
    }

    #[cfg(not(test))]
    pub fn navigate_native_webview(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        tab_id: &str,
        url: &str,
    ) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(webview) = app.get_webview(&Self::webview_label_for_tab(tab_id)) {
            if url == "about:blank" {
                let _ = webview.hide();
            } else if let Ok(parsed) = url::Url::parse(url) {
                let _ = webview.navigate(parsed);
            }
        }
        self.sync_native_webviews_locked(app);
    }

    /// The user took the tab somewhere: the size an agent gave the page no longer applies.
    pub fn release_viewport(&self, tab_id: &str) {
        let mut events = self.page_events.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(events) = events.get_mut(tab_id) {
            events.viewport = None;
        }
    }

    #[cfg(test)]
    pub fn reload_native_webview(
        self: &Arc<Self>,
        _app: &tauri::AppHandle,
        _tab_id: &str,
        _ignore_cache: bool,
    ) {
    }

    #[cfg(not(test))]
    pub fn reload_native_webview(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        tab_id: &str,
        ignore_cache: bool,
    ) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(webview) = app.get_webview(&Self::webview_label_for_tab(tab_id)) else {
            self.sync_native_webviews_locked(app);
            return;
        };
        self.touch_tab(tab_id);
        #[cfg(target_os = "linux")]
        if ignore_cache {
            let _ = webview.with_webview(|platform| {
                webkit2gtk::WebViewExt::reload_bypass_cache(&platform.inner());
            });
            return;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = ignore_cache;
        let _ = webview.reload();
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
    pub fn close_closed_thread_webviews(
        self: &Arc<Self>,
        _app: &tauri::AppHandle,
        _thread_id: &str,
    ) {
        let _guard = self
            .native_webview_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
    }

    /// Closes native child webviews belonging to `thread_id` only if that session is still
    /// closed, plus any resident `browser-tab-*` webviews whose session was pruned from
    /// memory, then syncs the active visible webview. Safe against `close` -> `open` races.
    #[cfg(not(test))]
    pub fn close_closed_thread_webviews(self: &Arc<Self>, app: &tauri::AppHandle, thread_id: &str) {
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

    /// The visible pixels of a tab, for the user's screenshot action.
    pub async fn capture_tab_screenshot_png(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        tab_id: &str,
        timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        let page = TabPage {
            manager: self,
            app,
            tab_id,
            deadline: Instant::now() + timeout,
        };
        match page.screenshot(false).await {
            Ok(shot) => Ok(shot.png),
            Err(error) => Err(error.message.to_string()),
        }
    }

    /// A picture of the page as a data URL while the panel shows one instead of the page.
    pub async fn capture_preview(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        tab_id: &str,
        timeout: Duration,
    ) -> Option<String> {
        if self.pictured_tab().as_deref() != Some(tab_id) {
            return None;
        }
        let page = TabPage {
            manager: self,
            app,
            tab_id,
            deadline: Instant::now() + timeout,
        };
        let png = page.thumbnail().await?;
        let data = base64::engine::general_purpose::STANDARD.encode(png);
        Some(format!("data:image/png;base64,{data}"))
    }

    fn tab_turn(&self, tab_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut turns = self.tab_turns.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(turns.entry(tab_id.to_string()).or_default())
    }

    /// Marks the tab as an agent's and keeps emptying the page's log buffer until the agent
    /// has left it alone, when the page may be hidden or closed again.
    fn use_tab(self: &Arc<Self>, app: &tauri::AppHandle, tab_id: &str) {
        let start = self.page_events(tab_id, |events| {
            events.agent_used = Some(Instant::now());
            !std::mem::replace(&mut events.collecting, true)
        });
        self.touch_tab(tab_id);
        if !start {
            return;
        }
        let (manager, app, tab_id) = (Arc::clone(self), app.clone(), tab_id.to_string());
        tauri::async_runtime::spawn(async move {
            while manager.thread_of_tab(&tab_id).is_some() && manager.agent_active(&tab_id) {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let page = TabPage {
                    manager: &manager,
                    app: &app,
                    tab_id: &tab_id,
                    deadline: Instant::now() + Duration::from_secs(1),
                };
                page.collect().await;
            }
            if manager.thread_of_tab(&tab_id).is_some() {
                manager.page_events(&tab_id, |events| events.collecting = false);
            } else {
                manager.forget_tab_usage(&tab_id);
            }
            let _ =
                tauri::async_runtime::spawn_blocking(move || manager.sync_native_webviews(&app))
                    .await;
        });
    }

    pub(crate) async fn execute_rpc_tool(
        self: &Arc<Self>,
        app_handle: Option<&tauri::AppHandle>,
        thread_id: &str,
        tool_name: &str,
        args: &serde_json::Value,
        uploads: Uploads<'_>,
    ) -> Result<serde_json::Value, BrowserRpcError> {
        let str_arg = |key: &str| args.get(key).and_then(|v| v.as_str()).map(str::to_string);
        let invalid = || BrowserRpcError::of("BrowserInvalidArguments");
        let timeout = args
            .get("timeoutMs")
            .and_then(|v| v.as_u64())
            .unwrap_or(10_000);
        let deadline = Instant::now() + Duration::from_millis(timeout.clamp(100, 30_000));
        let wait_until = |default| {
            LoadState::parse(args.get("waitUntil").and_then(|v| v.as_str()), default)
                .ok_or_else(invalid)
        };

        let reads_only = matches!(tool_name, "browser_status" | "browser_tabs");
        if !reads_only && self.user_annotates(thread_id) {
            return Err(BrowserRpcError::of("BrowserInterruptedByHuman"));
        }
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
                let url = str_arg("url");
                if url.as_deref().is_some_and(is_disallowed_tool_url_scheme) {
                    return Err(BrowserRpcError::of("BrowserNavigationBlocked"));
                }
                let show = args.get("show").and_then(|v| v.as_bool()).unwrap_or(true);
                let reuse = args.get("reuse").and_then(|v| v.as_bool()).unwrap_or(true);
                let before = self.get_state(thread_id);
                let created = before.tabs.is_empty() || !reuse;
                let state = if before.tabs.is_empty() {
                    self.open(BrowserOpenInput {
                        thread_id: thread_id.to_string(),
                        initial_url: url.clone(),
                    })
                } else if created {
                    self.new_tab(BrowserNewTabInput {
                        thread_id: thread_id.to_string(),
                        url: url.clone(),
                        activate: Some(true),
                    })
                } else if let Some(url) = &url {
                    self.navigate(BrowserNavigateInput {
                        thread_id: thread_id.to_string(),
                        tab_id: None,
                        url: url.clone(),
                    })
                } else if show && !before.open {
                    self.open(BrowserOpenInput {
                        thread_id: thread_id.to_string(),
                        initial_url: None,
                    })
                } else {
                    before
                };
                let tab = self.resolve_scoped_tab(thread_id, None)?;
                let disposition = if created { "created" } else { "reused" };
                let Some(app) = app_handle else {
                    return Self::without_app(navigated(&tab.id, &tab.url, None, "load"))
                        .map(|result| with(result, "disposition", disposition));
                };
                if show {
                    crate::emit_app_event(
                        app,
                        "desktop:browser-use-request-open-panel",
                        &serde_json::json!({ "threadId": thread_id }),
                    );
                }
                crate::emit_app_event(app, "desktop:browser-state", &state);
                let turn = self.tab_turn(&tab.id);
                let _turn = turn.lock().await;
                self.use_tab(app, &tab.id);
                let page = TabPage {
                    manager: self,
                    app,
                    tab_id: &tab.id,
                    deadline,
                };
                // An empty tab has no page: it gets one with its first address.
                let result = if tab.url == "about:blank" {
                    navigated(&tab.id, "about:blank", None, "load")
                } else if url.is_some() {
                    let arrived = page.go(Go::To(tab.url.clone()), LoadState::Load).await?;
                    navigated(&tab.id, text(&arrived["url"]), Some(&tab.url), "load")
                } else {
                    page.ensure().await?;
                    let page = page.details().await.map_err(|_| {
                        BrowserRpcError::of("BrowserRuntimeDisconnected").at(&tab.id)
                    })?;
                    navigated(&tab.id, text(&page["url"]), None, "load")
                };
                page.collect().await;
                Ok(self.with_dialogs(&tab.id, with(result, "disposition", disposition)))
            }
            "browser_navigate" | "browser_back" | "browser_forward" | "browser_reload" => {
                let annotated = match str_arg("annotationId") {
                    Some(id) if tool_name == "browser_navigate" => {
                        let page = self.annotated_page(thread_id, &id).filter(|(tab_id, _)| {
                            str_arg("tabId").map_or(true, |asked| &asked == tab_id)
                        });
                        Some(page.ok_or_else(|| BrowserRpcError::of("BrowserNavigationBlocked"))?)
                    }
                    _ => None,
                };
                let (annotated_tab, annotated_url) = annotated.unzip();
                let tab_id = annotated_tab.or_else(|| str_arg("tabId"));
                let tab = self.resolve_scoped_tab(thread_id, tab_id.as_deref())?;
                let wanted = wait_until(LoadState::DomContentLoaded)?;
                let turn = self.tab_turn(&tab.id);
                let _turn = turn.lock().await;
                let (target, asked) = match tool_name {
                    "browser_navigate" => {
                        let url = annotated_url
                            .or_else(|| str_arg("url"))
                            .ok_or_else(|| BrowserRpcError::of("BrowserNavigationBlocked"))?;
                        let url = self.begin_navigation(&tab.id, &url)?;
                        (Go::To(url.clone()), url)
                    }
                    "browser_reload" => (
                        Go::Reload {
                            ignore_cache: args.get("ignoreCache").and_then(|v| v.as_bool())
                                == Some(true),
                        },
                        tab.url.clone(),
                    ),
                    direction => {
                        let step = if direction == "browser_back" { -1 } else { 1 };
                        let url = self.step_tab_history(&tab.id, step).ok_or_else(|| {
                            BrowserRpcError::contextual(
                                "BrowserNavigationFailed",
                                "navigation",
                                false,
                            )
                            .at(&tab.id)
                        })?;
                        (Go::To(url.clone()), url)
                    }
                };
                let Some(app) = app_handle else {
                    return Self::without_app(navigated(&tab.id, &asked, None, wanted.name()));
                };
                crate::emit_app_event(app, "desktop:browser-state", &self.get_state(thread_id));
                self.use_tab(app, &tab.id);
                if asked == "about:blank" {
                    return Ok(navigated(&tab.id, &asked, None, wanted.name()));
                }
                let page = TabPage {
                    manager: self,
                    app,
                    tab_id: &tab.id,
                    deadline,
                };
                let arrived = page.go(target, wanted).await?;
                page.collect().await;
                let result = navigated(&tab.id, text(&arrived["url"]), Some(&asked), wanted.name());
                Ok(self.with_dialogs(&tab.id, result))
            }
            "browser_resize" => {
                let tab = self.resolve_scoped_tab(thread_id, str_arg("tabId").as_deref())?;
                let size = |key: &str, range: std::ops::RangeInclusive<u64>| {
                    args.get(key)
                        .and_then(|v| v.as_u64())
                        .filter(|value| range.contains(value))
                        .ok_or_else(invalid)
                };
                let (width, height) = (size("width", 320..=3_840)?, size("height", 240..=2_160)?);
                let requested = serde_json::json!({ "width": width, "height": height });
                let resized = |observed: serde_json::Value| {
                    serde_json::json!({
                        "tabId": tab.id,
                        "requested": requested,
                        "observed": observed,
                    })
                };
                self.page_events(&tab.id, |events| {
                    events.viewport = Some((width as f64, height as f64));
                });
                let Some(app) = app_handle else {
                    return Self::without_app(resized(
                        serde_json::json!({ "width": width, "height": height, "deviceScaleFactor": 1 }),
                    ));
                };
                let page = self.agent_page(app, &tab, deadline).await?;
                let _turn = page.0;
                let page = page.1;
                let (manager, for_sync) = (Arc::clone(self), app.clone());
                let _ = tauri::async_runtime::spawn_blocking(move || {
                    manager.sync_native_webviews(&for_sync);
                })
                .await;
                let observed = page.wait_for_size(width, height).await?;
                Ok(resized(observed))
            }
            "browser_screenshot" => {
                let tab = self.resolve_scoped_tab(thread_id, str_arg("tabId").as_deref())?;
                let full_page = args.get("fullPage").and_then(|v| v.as_bool()) == Some(true);
                let app =
                    app_handle.ok_or_else(|| BrowserRpcError::of("BrowserHostUnavailable"))?;
                let (_turn, page) = self.agent_page(app, &tab, deadline).await?;
                let shot = page.screenshot(full_page).await?;
                let image = serde_json::json!({
                    "mimeType": "image/png",
                    "width": shot.width,
                    "height": shot.height,
                    "byteLength": shot.png.len(),
                });
                let data = base64::engine::general_purpose::STANDARD.encode(&shot.png);
                Ok(serde_json::json!({
                    "structuredContent": {
                        "tabId": tab.id,
                        "url": bounded_non_empty_url(&shot.url),
                        "capturedAt": now_rfc3339_utc(),
                        "mode": if shot.full_page { "fullPage" } else { "viewport" },
                        "clipped": shot.clipped,
                        "image": image,
                    },
                    "image": with(image, "data", &data),
                }))
            }
            "browser_logs" => {
                let tab = self.resolve_scoped_tab(thread_id, str_arg("tabId").as_deref())?;
                let include = |key: &str| args.get(key).and_then(|v| v.as_bool()) != Some(false);
                let (console, network) = (include("includeConsole"), include("includeNetwork"));
                if !console && !network {
                    return Err(invalid());
                }
                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(100);
                let app =
                    app_handle.ok_or_else(|| BrowserRpcError::of("BrowserHostUnavailable"))?;
                let (_turn, page) = self.agent_page(app, &tab, deadline).await?;
                page.collect().await;
                let (mut entries, dropped) = self.page_events(&tab.id, |events| {
                    let wanted = |entry: &&serde_json::Value| {
                        if entry["kind"] == "console" {
                            console
                        } else {
                            network
                        }
                    };
                    let entries: Vec<_> = events.logs.iter().filter(wanted).cloned().collect();
                    (entries, events.dropped)
                });
                let found = entries.len();
                entries.drain(..found.saturating_sub(limit.clamp(1, 200) as usize));
                // The newest entries that fit the response limit.
                let mut size = 0;
                let fitting = entries
                    .iter()
                    .rev()
                    .take_while(|entry| {
                        size += entry.to_string().len() + 1;
                        size < 480 * 1024
                    })
                    .count();
                entries.drain(..entries.len() - fitting);
                Ok(self.with_dialogs(
                    &tab.id,
                    serde_json::json!({
                        "tabId": tab.id,
                        "startedAt": self.tab_started_at(&tab.id),
                        "capturedAt": now_rfc3339_utc(),
                        "truncated": entries.len() < found,
                        "entries": entries,
                        "droppedCount": dropped,
                    }),
                ))
            }
            "browser_close" => {
                let tab = self.resolve_scoped_tab(thread_id, str_arg("tabId").as_deref())?;
                let state = self.close_tab(BrowserTabInput {
                    thread_id: thread_id.to_string(),
                    tab_id: tab.id.clone(),
                });
                if let Some(app) = app_handle {
                    crate::emit_app_event(app, "desktop:browser-state", &state);
                    self.native_step(app, &tab.id, NativeStep::Close).await;
                }
                Ok(serde_json::json!({
                    "closedTabId": tab.id,
                    "activeTabId": state.active_tab_id,
                }))
            }
            "browser_run" => {
                let tab = self.resolve_scoped_tab(thread_id, str_arg("tabId").as_deref())?;
                let code =
                    str_arg("code").filter(|code| !code.trim().is_empty() && code.len() <= 16_384);
                let code = code.ok_or_else(invalid)?;
                let app =
                    app_handle.ok_or_else(|| BrowserRpcError::of("BrowserHostUnavailable"))?;
                let known = self.get_state(thread_id).tabs.len();
                let (_turn, page) = self.agent_page(app, &tab, deadline).await?;
                let outcome = page.run(&code).await;
                page.collect_late().await;
                let (value, size) = outcome?;
                let mut result = serde_json::json!({
                    "tabId": tab.id,
                    "value": value,
                    "serializedByteCount": size,
                });
                // A tab the script's page opened.
                let state = self.get_state(thread_id);
                if state.tabs.len() > known {
                    let opened = state.tabs.iter().rev();
                    if let Some(opened) = opened
                        .into_iter()
                        .find(|t| t.opener_tab_id.as_deref() == Some(&tab.id))
                    {
                        result["openedTabId"] = serde_json::json!(opened.id);
                    }
                }
                Ok(self.with_dialogs(&tab.id, result))
            }
            "browser_upload" => {
                let tab = self.resolve_scoped_tab(thread_id, str_arg("tabId").as_deref())?;
                let paths: Vec<String> = args
                    .get("paths")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .filter(|paths: &Vec<String>| (1..=32).contains(&paths.len()))
                    .ok_or_else(invalid)?;
                let target = args.get("target").ok_or_else(invalid)?;
                let app =
                    app_handle.ok_or_else(|| BrowserRpcError::of("BrowserHostUnavailable"))?;
                let (_turn, page) = self.agent_page(app, &tab, deadline).await?;
                let result = page.upload(uploads, target, &paths).await?;
                page.collect().await;
                Ok(self.with_dialogs(&tab.id, result))
            }
            _ => Err(BrowserRpcError::of("BrowserInputUnsupported")),
        }
    }

    /// Session bookkeeping has no app in unit tests. Anywhere else no page would have moved.
    fn without_app(result: serde_json::Value) -> Result<serde_json::Value, BrowserRpcError> {
        if cfg!(test) {
            Ok(result)
        } else {
            Err(BrowserRpcError::of("BrowserHostUnavailable"))
        }
    }

    /// The tab's page, ready to act on, with the tab reserved for this tool call.
    async fn agent_page<'a>(
        self: &'a Arc<Self>,
        app: &'a tauri::AppHandle,
        tab: &'a BrowserTabState,
        deadline: Instant,
    ) -> Result<(tokio::sync::OwnedMutexGuard<()>, TabPage<'a>), BrowserRpcError> {
        // An empty tab has no page to act on.
        if tab.url == "about:blank" {
            return Err(BrowserRpcError::of("BrowserInputUnsupported").at(&tab.id));
        }
        let turn = tokio::time::timeout_at(deadline.into(), self.tab_turn(&tab.id).lock_owned())
            .await
            .map_err(|_| BrowserRpcError::of("BrowserTimeout").at(&tab.id))?;
        self.use_tab(app, &tab.id);
        let page = TabPage {
            manager: self,
            app,
            tab_id: &tab.id,
            deadline,
        };
        page.ensure().await?;
        Ok((turn, page))
    }

    /// Adds the dialogs answered since the last tool call.
    fn with_dialogs(&self, tab_id: &str, mut result: serde_json::Value) -> serde_json::Value {
        let dialogs = self.page_events(tab_id, |events| std::mem::take(&mut events.dialogs));
        if !dialogs.is_empty() {
            result["dialogs"] = serde_json::Value::Array(dialogs);
        }
        result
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
                    BrowserRpcError::of("BrowserAuthorizationDenied").to_json_rpc_error(id)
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
                        &BrowserRpcError::of("BrowserAuthorizationDenied").to_json_rpc_error(id),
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
                    BrowserRpcError::of("BrowserInvalidArguments").to_json_rpc_error(id)
                } else {
                    match self
                        .execute_rpc_tool(
                            app_handle,
                            thread_id,
                            tool_name,
                            &arguments,
                            Uploads::Workspace(
                                params.get("workspace_root").and_then(|v| v.as_str()),
                            ),
                        )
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

    /// Runs a tool call that an agent on a connected host sent through the app's window.
    pub(crate) async fn run_host_tool(
        self: &Arc<Self>,
        app: Option<&tauri::AppHandle>,
        input: BrowserHostToolInput,
    ) -> serde_json::Value {
        let (stop, stopped) = tokio::sync::oneshot::channel();
        if let Ok(mut running) = self.host_tools.lock() {
            running.insert(input.request_id.clone(), stop);
        }
        let uploads = Uploads::Sent(&input.files);
        let tool = self.execute_rpc_tool(
            app,
            &input.thread_id,
            &input.tool,
            &input.arguments,
            uploads,
        );
        // Dropping the tool stops it.
        let outcome = tokio::select! {
            outcome = tool => outcome,
            Ok(()) = stopped => Err(BrowserRpcError::of("BrowserTimeout")),
        };
        if let Ok(mut running) = self.host_tools.lock() {
            running.remove(&input.request_id);
        }
        match outcome {
            Ok(result) => serde_json::json!({ "result": result }),
            Err(error) => serde_json::json!({ "error": error.to_contract() }),
        }
    }

    pub(crate) fn cancel_host_tool(&self, request_id: &str) {
        let running = self.host_tools.lock().ok();
        if let Some(stop) = running.and_then(|mut running| running.remove(request_id)) {
            let _ = stop.send(());
        }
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
    stream: S,
    manager: Arc<BrowserManager>,
    app_handle: Option<tauri::AppHandle>,
) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut session_id: Option<String> = None;
    let mut header = [0u8; 4];
    if reader.read_exact(&mut header).await.is_err() {
        return Ok(());
    }
    loop {
        let len = u32::from_ne_bytes(header) as usize;
        if len == 0 || len > MAX_BROWSER_PIPE_FRAME_BYTES {
            return Ok(());
        }
        let mut payload = vec![0u8; len];
        reader.read_exact(&mut payload).await?;
        let Ok(raw_json) = String::from_utf8(payload) else {
            return Ok(());
        };
        let answer =
            manager.handle_rpc_json_message(app_handle.as_ref(), &mut session_id, &raw_json);
        tokio::pin!(answer);
        let mut next = [0u8; 4];
        let waiting = reader.read_exact(&mut next);
        tokio::pin!(waiting);
        // A caller that hangs up cancelled its tool: the page must not keep being acted on.
        let (response, mut early) = tokio::select! {
            response = &mut answer => (response, None),
            read = &mut waiting => match read {
                Ok(_) => (answer.await, Some(())),
                Err(_) => return Ok(()),
            },
        };
        if let Some(response) = response {
            let bytes = response.as_bytes();
            writer
                .write_all(&(bytes.len() as u32).to_ne_bytes())
                .await?;
            writer.write_all(bytes).await?;
            writer.flush().await?;
        }
        if early.take().is_none() && waiting.await.is_err() {
            return Ok(());
        }
        header = next;
    }
}

/// Tells the app about a tab that changed by itself.
#[cfg(not(test))]
fn announce(app: &tauri::AppHandle, state: ThreadBrowserState) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        crate::emit_app_event(&app, "desktop:browser-state", &state);
    });
}

fn text(value: &serde_json::Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn with(mut record: serde_json::Value, key: &str, value: &str) -> serde_json::Value {
    record[key] = serde_json::json!(value);
    record
}

/// A navigation result. `asked` is listed when the page went somewhere else from there.
fn navigated(tab_id: &str, url: &str, asked: Option<&str>, load_state: &str) -> serde_json::Value {
    let same = |a: &str, b: &str| {
        url::Url::parse(a)
            .ok()
            .zip(url::Url::parse(b).ok())
            .map_or(a == b, |(a, b)| a == b)
    };
    let redirects: Vec<String> = asked
        .filter(|asked| !same(asked, url))
        .map(bounded_non_empty_url)
        .into_iter()
        .collect();
    serde_json::json!({
        "tabId": tab_id,
        "finalUrl": bounded_non_empty_url(url),
        "redirects": redirects,
        "loadState": load_state,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn agents_return_to_annotated_pages_and_wait_while_the_user_picks() {
        let manager = Arc::new(BrowserManager::new());
        let opened = manager.open(BrowserOpenInput {
            thread_id: "t-1".into(),
            initial_url: Some("https://example.com/now".into()),
        });
        let tab_id = opened.active_tab_id.unwrap();
        let remember = |live_url: &str, id: &str| {
            manager.remember_annotations(BrowserAnnotationsRememberInput {
                thread_id: "t-1".into(),
                tab_id: tab_id.clone(),
                live_url: live_url.into(),
                annotation_ids: vec![id.into()],
            });
        };
        remember("https://example.com/docs?token=x", "a-1");
        remember("javascript:alert(1)", "a-2");
        let navigate = |thread: &'static str, id: &'static str| {
            let manager = Arc::clone(&manager);
            async move {
                let args = serde_json::json!({ "annotationId": id });
                manager
                    .execute_rpc_tool(
                        None,
                        thread,
                        "browser_navigate",
                        &args,
                        Uploads::Workspace(None),
                    )
                    .await
            }
        };
        navigate("t-1", "a-1").await.unwrap();
        assert_eq!(
            manager.tab_url("t-1", &tab_id).as_deref(),
            Some("https://example.com/docs?token=x")
        );
        assert!(navigate("t-1", "a-2").await.is_err());
        assert!(navigate("t-2", "a-1").await.is_err());

        manager.page_events(&tab_id, |events| events.annotating = Some(Instant::now()));
        assert!(navigate("t-1", "a-1").await.is_err());
        let tabs = manager
            .execute_rpc_tool(
                None,
                "t-1",
                "browser_tabs",
                &serde_json::json!({}),
                Uploads::Workspace(None),
            )
            .await;
        assert!(tabs.is_ok());
    }

    #[tokio::test]
    async fn runs_and_stops_the_tools_of_a_connected_host() {
        let manager = Arc::new(BrowserManager::new());
        let input = |id: &str, tool: &str, arguments: serde_json::Value| {
            serde_json::from_value::<BrowserHostToolInput>(serde_json::json!({
                "requestId": id, "threadId": "far", "tool": tool, "arguments": arguments,
            }))
            .unwrap()
        };
        let open = serde_json::json!({ "url": "https://example.com" });
        let opened = manager.run_host_tool(None, input("1", "browser_open", open)).await;
        assert_eq!(opened["result"]["disposition"], "created", "{opened}");
        let file = serde_json::json!({ "url": "file:///etc/passwd" });
        let blocked = manager.run_host_tool(None, input("2", "browser_open", file)).await;
        assert_eq!(blocked["error"]["code"], "BrowserNavigationBlocked");
        assert_eq!(blocked["error"]["phase"], "navigation");
        assert!(manager.host_tools.lock().unwrap().is_empty());

        // A tab that another call holds makes the next one wait, until its host stops it.
        let tab = manager.get_state("far").active_tab_id.unwrap();
        let turn = manager.tab_turn(&tab);
        let _held = turn.lock().await;
        let back = input("3", "browser_back", serde_json::json!({}));
        let stop = async {
            while !manager.host_tools.lock().unwrap().contains_key("3") {
                tokio::task::yield_now().await;
            }
            manager.cancel_host_tool("3");
        };
        let run = manager.run_host_tool(None, back);
        let limit = Duration::from_secs(5);
        let (stopped, ()) = tokio::time::timeout(limit, async { tokio::join!(run, stop) })
            .await
            .unwrap();
        assert_eq!(stopped["error"]["code"], "BrowserTimeout", "{stopped}");
    }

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
        // Without the app there are no pixels, and no stand-in for them.
        assert_eq!(
            shot_resp["error"]["data"]["error"]["code"],
            "BrowserHostUnavailable"
        );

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
pub(crate) mod linux_overlay {
    use gtk::prelude::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Panel rect per tab webview (logical pixels from the window's content origin).
    type Rect = (i32, i32, i32, i32);
    static RECTS: Mutex<Option<HashMap<String, Rect>>> = Mutex::new(None);

    fn is_parked(x: i32) -> bool {
        x <= super::PARKED_X as i32
    }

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
            child.set_opacity(if is_parked(rect.0) { 0.0 } else { 1.0 });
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
        overlay.connect_get_child_position(|overlay, widget| {
            let (mut x, mut y, w, h) = rect_for(widget.widget_name().as_str())?;
            if is_parked(x) {
                // One transparent pixel stays in the corner: WebKit runs animation frames only
                // for a page that is drawn.
                x = overlay.allocated_width() - 1;
                y = overlay.allocated_height() - 1;
            }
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
pub(crate) mod linux_overlay {
    pub fn remove(_label: &str) {}
}
