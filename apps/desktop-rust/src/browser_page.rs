// FILE: browser_page.rs
// Purpose: Drives one in-app browser tab for the `browser_*` agent tools: runs the page
//          runtime's operations, waits for navigations, captures pixels, attaches files, and
//          runs `browser_run` scripts in the shared QuickJS sandbox.
// Layer: Desktop Browser runtime. Everything a page returns is untrusted data.

use std::borrow::Cow;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use saint_script::{Limits, RpcRequest};
use serde_json::{json, Value};
use tauri::Manager as _;

use crate::browser::{
    truncate_utf8_bytes, BrowserManager, BrowserRpcError, MAX_BROWSER_SCREENSHOT_BYTES,
};

#[cfg(not(test))]
pub(crate) const PAGE_RUNTIME: &str = include_str!("browser_page.js");

/// The picker, comment box and markers the user annotates a page with. The page must not learn
/// `key`: whoever has it can read the comments.
#[cfg(not(test))]
pub(crate) fn annotation_script(key: &str) -> String {
    let guest = include_str!("../dist-bridge/browserAnnotationsGuest.iife.js");
    format!("((__SAINT_GUEST_KEY__)=>{{\n{guest}\n}})({});", json!(key))
}

/// More than the largest result a tool may return.
const MAX_ANSWER_BYTES: usize = 16 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(40);
/// One answer from the page; a page whose script never yields does not answer.
const EVAL_TIMEOUT: Duration = Duration::from_secs(4);
/// How long an action waits for its element, like a reader would.
const ACTION_TIMEOUT_MS: u64 = 5_000;
/// How long after an operation the page's dialogs are still answered for the agent.
const DIALOG_WINDOW_MS: u64 = 3_000;
const MAX_RESULT_BYTES: usize = 262_144;
const MAX_SCRIPT_CALLS: usize = 1_000;
const MAX_UPLOAD_BYTES: u64 = 32 * 1024 * 1024;
/// A multiple of three, so that the base64 pieces join without padding inside.
const UPLOAD_PART_BYTES: usize = 384 * 1024;
const THUMBNAIL_WIDTH: u32 = 960;
const MAX_IMAGE_WIDTH: u32 = 3_840;
const MAX_IMAGE_HEIGHT: u32 = 16_384;

/// The sandbox of a script that starts on the page at `url`.
fn script_host(url: &str) -> saint_script::Host {
    saint_script::Host {
        bootstrap: Cow::Owned(format!(
            "globalThis.__saintPageUrl = {};\n{}",
            json!(url),
            include_str!("browser_script.js")
        )),
        prepare: |source| Ok(source.to_string()),
        stack_bytes: 8 * 1024 * 1024,
    }
}

/// Why an operation did not run: a contract error code, and what the page said about it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Refusal {
    code: String,
    detail: Option<String>,
}

impl Refusal {
    fn new(code: &str) -> Self {
        Self {
            code: code.to_string(),
            detail: None,
        }
    }

    fn error(&self, tab_id: &str) -> BrowserRpcError {
        BrowserRpcError::of(&self.code).at(tab_id)
    }
}

/// Codes that can clear up while the page is still settling.
fn may_clear_up(code: &str) -> bool {
    matches!(
        code,
        "BrowserTargetNotFound"
            | "BrowserTargetNotVisible"
            | "BrowserTargetNotEnabled"
            | "BrowserTargetNotEditable"
            | "BrowserTargetObscured"
            | "BrowserTimeout"
            | "Missing"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd)]
pub(crate) enum LoadState {
    Commit,
    DomContentLoaded,
    Load,
    NetworkIdle,
}

impl LoadState {
    pub(crate) fn parse(raw: Option<&str>, default: Self) -> Option<Self> {
        Some(match raw {
            None => default,
            Some("commit") => Self::Commit,
            Some("domcontentloaded") => Self::DomContentLoaded,
            Some("load") => Self::Load,
            Some("networkidle") => Self::NetworkIdle,
            Some(_) => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::DomContentLoaded => "domcontentloaded",
            Self::Load => "load",
            Self::NetworkIdle => "networkidle",
        }
    }

    fn reached(self, page: &Value) -> bool {
        let ready = page["ready"].as_str().unwrap_or_default();
        match self {
            Self::Commit => true,
            Self::DomContentLoaded => ready != "loading",
            Self::Load => ready == "complete",
            Self::NetworkIdle => ready == "complete" && page["idle"] == true,
        }
    }
}

/// What starts a navigation.
pub(crate) enum Go {
    To(String),
    Reload { ignore_cache: bool },
}

pub(crate) struct TabPage<'a> {
    pub manager: &'a Arc<BrowserManager>,
    pub app: &'a tauri::AppHandle,
    pub tab_id: &'a str,
    pub deadline: Instant,
}

impl TabPage<'_> {
    fn webview(&self) -> Option<tauri::Webview> {
        self.app
            .get_webview(&BrowserManager::webview_label_for_tab(self.tab_id))
    }

    fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// The value `expression`, a call on the page runtime `b`, answers with.
    async fn ask(&self, expression: &str) -> Result<Value, Refusal> {
        self.envelope(expression)
            .await
            .map(|mut answer| answer["value"].take())
    }

    /// The whole answer: `{ value }`, or `{ pending }` for a promise.
    async fn envelope(&self, expression: &str) -> Result<Value, Refusal> {
        let script = format!(
            "(()=>{{const b=window.__saintBrowser;if(!b)return '{{\"code\":\"Missing\"}}';\
             try{{return JSON.stringify({expression})}}catch(e){{return JSON.stringify(\
             {{code:\"BrowserEvaluationFailed\",detail:String(e&&e.message||e).slice(0,500)}})}}}})()"
        );
        // No answer: the document was replaced while the script ran.
        let answer = self
            .answer(script)
            .await?
            .ok_or_else(|| Refusal::new("Missing"))?;
        if let Some(code) = answer["code"].as_str() {
            return Err(Refusal {
                code: code.to_string(),
                detail: answer["detail"].as_str().map(str::to_string),
            });
        }
        Ok(answer)
    }

    /// What `script`, which returns a JSON text, answers with.
    async fn answer(&self, script: String) -> Result<Option<Value>, Refusal> {
        let Some(webview) = self.webview() else {
            return Err(Refusal::new("BrowserRuntimeDisconnected"));
        };
        let (send, receive) = tokio::sync::oneshot::channel::<Option<String>>();
        run_script(&webview, script, send);
        let answer = tokio::time::timeout(EVAL_TIMEOUT.min(self.left()), receive)
            .await
            .map_err(|_| Refusal::new("BrowserTimeout"))?
            .ok()
            .flatten()
            .filter(|json| json.len() <= MAX_ANSWER_BYTES);
        Ok(answer
            .and_then(|json| serde_json::from_str::<Value>(&json).ok())
            // The page answers with a JSON text, which the engine quotes once more.
            .and_then(|text| serde_json::from_str::<Value>(text.as_str()?).ok()))
    }

    /// Hands commands to the page's annotation script and returns its messages, with the
    /// address the page really has.
    pub(crate) async fn annotate(&self, key: &str, commands: &Value) -> Option<(String, Value)> {
        let script = format!(
            "window.__saintAnnotations?window.__saintAnnotations({},{commands}):null",
            json!(key)
        );
        let messages = self.answer(script).await.ok()??;
        let webview = self.webview()?;
        let url = tokio::task::spawn_blocking(move || webview.url())
            .await
            .ok()?
            .ok()?;
        Some((url.to_string(), messages))
    }

    pub(crate) async fn state(&self) -> Result<Value, Refusal> {
        self.ask(&format!("b.state({DIALOG_WINDOW_MS})")).await
    }

    /// Where the page is and what it calls itself.
    pub(crate) async fn details(&self) -> Result<Value, Refusal> {
        self.retry(self.deadline, || self.ask("b.state(0)")).await
    }

    /// `collect`, also when the script used up the deadline.
    pub(crate) async fn collect_late(&self) {
        let late = TabPage {
            deadline: Instant::now() + Duration::from_secs(1),
            ..*self
        };
        late.collect().await;
    }

    /// Waits for the page to lay out at the size it was given and reports what it sees.
    pub(crate) async fn wait_for_size(
        &self,
        width: u64,
        height: u64,
    ) -> Result<Value, BrowserRpcError> {
        let until = Instant::now() + Duration::from_secs(2);
        let mut seen = Value::Null;
        while Instant::now() < until.min(self.deadline) {
            if let Ok(mut page) = self.state().await {
                seen = page["viewport"].take();
                let close = |key: &str, wanted: u64| {
                    seen[key]
                        .as_u64()
                        .is_some_and(|value| value.abs_diff(wanted) <= 1)
                };
                if close("width", width) && close("height", height) {
                    break;
                }
            }
            tokio::time::sleep(POLL).await;
        }
        let side = |key: &str, max: u64| seen[key].as_u64().map(|value| value.clamp(1, max));
        match (side("width", 3_840), side("height", 2_160)) {
            (Some(width), Some(height)) => Ok(json!({
                "width": width,
                "height": height,
                "deviceScaleFactor": seen["deviceScaleFactor"].as_f64().unwrap_or(1.0).clamp(0.25, 8.0),
            })),
            _ => Err(BrowserRpcError::of("BrowserRuntimeDisconnected").at(self.tab_id)),
        }
    }

    /// Polls `attempt` until it answers, refuses for good, or `until` passes.
    async fn retry<F, Fut>(&self, until: Instant, attempt: F) -> Result<Value, Refusal>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<Value, Refusal>>,
    {
        let until = until.min(self.deadline);
        loop {
            match attempt().await {
                Err(refusal) if may_clear_up(&refusal.code) => {
                    if Instant::now() + POLL >= until {
                        return Err(if refusal.code == "Missing" {
                            Refusal::new("BrowserTimeout")
                        } else {
                            refusal
                        });
                    }
                    tokio::time::sleep(POLL).await;
                }
                settled => return settled,
            }
        }
    }

    /// Waits until the document that is current reaches `wanted`; `replaced` names the mark
    /// of the document that must be gone first.
    pub(crate) async fn wait_loaded(
        &self,
        wanted: LoadState,
        replaced: Option<&str>,
        same_document: Option<&str>,
        until: Instant,
    ) -> Result<Value, Refusal> {
        self.retry(until, || async {
            if let Some(code) = self.manager.page_events(self.tab_id, |e| e.failure.take()) {
                return Err(Refusal::new(code));
            }
            let page = self.state().await?;
            let still_old = replaced.is_some() && page["token"].as_str() == replaced;
            let moved = same_document.is_some_and(|url| page["url"].as_str() == Some(url));
            if (still_old && !moved) || !wanted.reached(&page) {
                return Err(Refusal::new("BrowserTimeout"));
            }
            Ok(page)
        })
        .await
    }

    /// Navigates and waits for the new document. Returns the page state it settled in.
    pub(crate) async fn go(&self, target: Go, wanted: LoadState) -> Result<Value, BrowserRpcError> {
        let failed = |refusal: Refusal| match refusal.code.as_str() {
            "BrowserTimeout" => {
                BrowserRpcError::contextual("BrowserTimeout", "navigation", true).at(self.tab_id)
            }
            _ => refusal.error(self.tab_id),
        };
        self.manager.page_events(self.tab_id, |e| e.failure = None);
        let token = uuid::Uuid::new_v4().simple().to_string();
        let before = match self.webview() {
            Some(_) => self.state().await.ok(),
            None => None,
        };
        if before.is_some() {
            self.collect().await;
            let _ = self.ask(&format!("b.mark({})", json!(token))).await;
        }
        let same_document = match &target {
            Go::To(url) => before
                .as_ref()
                .and_then(|page| page["url"].as_str())
                .and_then(|from| differs_in_fragment_only(from, url)),
            Go::Reload { .. } => None,
        };
        let native = match target {
            Go::To(url) => crate::browser::NativeStep::Navigate(url),
            Go::Reload { ignore_cache } => crate::browser::NativeStep::Reload { ignore_cache },
        };
        self.manager
            .native_step(self.app, self.tab_id, native)
            .await;
        self.wait_loaded(
            wanted,
            Some(&token),
            same_document.as_deref(),
            self.deadline,
        )
        .await
        .map_err(failed)
    }

    /// Makes sure the tab has a page to act on, also when nobody is looking at it.
    pub(crate) async fn ensure(&self) -> Result<(), BrowserRpcError> {
        self.manager.page_events(self.tab_id, |e| {
            e.failure = None;
            e.acted = false;
        });
        if self.webview().is_none() {
            self.manager
                .native_step(self.app, self.tab_id, crate::browser::NativeStep::Show)
                .await;
        }
        self.wait_loaded(LoadState::Commit, None, None, self.deadline)
            .await
            .map(|_| ())
            .map_err(|refusal| refusal.error(self.tab_id))
    }

    /// Moves what the page recorded into the host, where it survives the next navigation.
    pub(crate) async fn collect(&self) {
        let Ok(mut drained) = self.ask("b.drain()").await else {
            return;
        };
        self.manager.page_events(self.tab_id, |events| {
            events.dropped += drained["dropped"].as_u64().unwrap_or(0).min(1_000_000);
            if let Value::Array(entries) = drained["logs"].take() {
                events.add_logs(entries.iter().filter_map(clean_log_entry));
            }
            if let Value::Array(dialogs) = drained["dialogs"].take() {
                events
                    .dialogs
                    .extend(dialogs.iter().filter_map(clean_dialog));
                events.dialogs.truncate(20);
            }
        });
    }

    async fn act(&self, name: &str, input: &Value, timeout_ms: u64) -> Result<Value, Refusal> {
        let call = format!("b.call({},{input},{DIALOG_WINDOW_MS})", json!(name));
        let until = Instant::now() + Duration::from_millis(timeout_ms);
        let value = self.retry(until, || self.ask(&call)).await?;
        if matches!(
            name,
            "click" | "press" | "keyboard" | "mouse" | "check" | "select"
        ) {
            self.manager.page_events(self.tab_id, |e| e.acted = true);
            self.settle().await?;
        }
        Ok(value)
    }

    /// Lets a navigation the action started reach its document before the next step.
    async fn settle(&self) -> Result<(), Refusal> {
        let token = uuid::Uuid::new_v4().simple().to_string();
        if self.ask(&format!("b.mark({})", json!(token))).await.is_ok() {
            tokio::time::sleep(POLL).await;
            if let Ok(page) = self.state().await {
                if page["token"] == token.as_str() && page["leaving"] != true {
                    return Ok(());
                }
            }
        }
        let until = Instant::now() + Duration::from_millis(ACTION_TIMEOUT_MS);
        match self
            .wait_loaded(LoadState::DomContentLoaded, Some(&token), None, until)
            .await
        {
            // The click asked for a file; the script must know that it did not get one.
            Err(refusal) if refusal.code == "BrowserDownloadApprovalRequired" => Err(refusal),
            _ => Ok(()),
        }
    }

    async fn evaluate(&self, args: &Value) -> Result<Value, Refusal> {
        let Some(function) = args["fn"].as_str() else {
            return Err(Refusal::new("BrowserInvalidArguments"));
        };
        let (steps, all) = (&args["steps"], args["all"] == true);
        let argument = &args["argument"];
        let call = if steps.is_null() {
            format!("()=>({function})({argument})")
        } else {
            format!("(target)=>({function})(target,{argument})")
        };
        // The document must be there first: a repeated run could repeat its effects.
        self.retry(self.deadline, || self.state()).await?;
        let mut answer = self
            .envelope(&format!(
                "b.evaluate({call},{steps},{all},{DIALOG_WINDOW_MS})"
            ))
            .await
            .map_err(evaluation_gone)?;
        while let Some(id) = answer["pending"].as_u64() {
            if self.left().is_zero() {
                return Err(Refusal::new("BrowserTimeout"));
            }
            tokio::time::sleep(POLL / 2).await;
            answer = self
                .envelope(&format!("b.take({id},{DIALOG_WINDOW_MS})"))
                .await
                .map_err(evaluation_gone)?;
        }
        Ok(answer["value"].take())
    }

    /// One call of the script's `page` object.
    async fn script_call(&self, request: RpcRequest) -> Result<Option<Value>, Refusal> {
        let args = &request.args;
        let budget = |default: u64| {
            args["timeout"]
                .as_u64()
                .filter(|ms| *ms > 0)
                .unwrap_or(default)
        };
        let whole = u64::try_from(self.left().as_millis()).unwrap_or(u64::MAX);
        let load = |key: &str| {
            LoadState::parse(args[key].as_str(), LoadState::Load)
                .ok_or_else(|| Refusal::new("BrowserInvalidArguments"))
        };
        Ok(Some(match request.method.as_str() {
            "act" => {
                let name = args["name"].as_str().unwrap_or_default();
                self.act(name, &args["input"], budget(ACTION_TIMEOUT_MS))
                    .await?
            }
            "read" => {
                let call = format!(
                    "b.call({},{},{DIALOG_WINDOW_MS})",
                    args["name"], args["input"]
                );
                let until = Instant::now() + Duration::from_millis(ACTION_TIMEOUT_MS);
                // Only a missing document is waited for; a read reports what is there.
                loop {
                    match self.ask(&call).await {
                        Err(r) if r.code == "Missing" && Instant::now() < until => {
                            tokio::time::sleep(POLL).await;
                        }
                        answer => break answer?,
                    }
                }
            }
            "evaluate" => self.evaluate(args).await?,
            "waitForFunction" => {
                let until = Instant::now() + Duration::from_millis(budget(whole));
                loop {
                    let value = self.evaluate(args).await?;
                    if !matches!(&value, Value::Null | Value::Bool(false))
                        && value != 0
                        && value != ""
                    {
                        break value;
                    }
                    if Instant::now() + POLL >= until.min(self.deadline) {
                        return Err(Refusal::new("BrowserTimeout"));
                    }
                    tokio::time::sleep(POLL).await;
                }
            }
            "title" => self.retry(self.deadline, || self.state()).await?["title"].take(),
            "viewport" => self.retry(self.deadline, || self.state()).await?["viewport"].take(),
            "goto" => {
                let url = args["url"].as_str().unwrap_or_default();
                let from = self.retry(self.deadline, || self.state()).await?["url"].take();
                let url = &from_page(from.as_str().unwrap_or_default(), url);
                let url = self
                    .manager
                    .begin_navigation(self.tab_id, url)
                    .map_err(|error| Refusal::new(error.code))?;
                self.go(Go::To(url), load("waitUntil")?)
                    .await
                    .map_err(|error| Refusal::new(error.code))?["url"]
                    .take()
            }
            "reload" => self
                .go(
                    Go::Reload {
                        ignore_cache: false,
                    },
                    load("waitUntil")?,
                )
                .await
                .map_err(|error| Refusal::new(error.code))?["url"]
                .take(),
            "back" | "forward" => {
                let step = if request.method == "back" { -1 } else { 1 };
                match self.manager.step_tab_history(self.tab_id, step) {
                    None => Value::Null,
                    Some(url) => self
                        .go(Go::To(url), load("waitUntil")?)
                        .await
                        .map_err(|error| Refusal::new(error.code))?["url"]
                        .take(),
                }
            }
            "waitForLoadState" => {
                let until = Instant::now() + Duration::from_millis(budget(whole));
                self.wait_loaded(load("state")?, None, None, until).await?;
                return Ok(None);
            }
            "waitForURL" => {
                let test = format!(
                    "b.evaluate(()=>new RegExp({},{}).test(location.href),null,false,{DIALOG_WINDOW_MS})",
                    args["url"]["source"], args["url"]["flags"]
                );
                let until = Instant::now() + Duration::from_millis(budget(whole));
                self.retry(until, || async {
                    match self.ask(&test).await? {
                        Value::Bool(true) => Ok(Value::Null),
                        _ => Err(Refusal::new("BrowserTimeout")),
                    }
                })
                .await?;
                self.wait_loaded(load("waitUntil")?, None, None, until)
                    .await?;
                return Ok(None);
            }
            "sleep" => {
                let ms = args["ms"].as_u64().unwrap_or(0);
                tokio::time::sleep(Duration::from_millis(ms).min(self.left())).await;
                return Ok(None);
            }
            _ => return Err(Refusal::new("BrowserInputUnsupported")),
        }))
    }

    /// `browser_run`: the script's returned value and its size in JSON.
    pub(crate) async fn run(&self, code: &str) -> Result<(Value, usize), BrowserRpcError> {
        let limits = Limits {
            timeout_ms: u64::try_from(self.left().as_millis()).unwrap_or(u64::MAX),
            max_rpc_calls: MAX_SCRIPT_CALLS,
            ..Limits::default()
        };
        let start = self
            .retry(self.deadline, || self.state())
            .await
            .map_err(|refusal| refusal.error(self.tab_id))?;
        let host = script_host(start["url"].as_str().unwrap_or_default());
        let outcome = saint_script::execute(host, code.to_string(), limits, |request| {
            let answer = self.script_call(request);
            async move {
                let value = answer.await.map_err(|refusal| match refusal.detail {
                    Some(detail) => format!("{}: {detail}", refusal.code),
                    None => refusal.code,
                })?;
                let url = self.state().await.ok().map(|mut page| page["url"].take());
                Ok(Some(json!({ "value": value, "url": url })))
            }
        })
        .await;
        // A download shows only once the server answers, after the click that asked for it.
        if outcome.result.is_ok() && self.manager.page_events(self.tab_id, |e| e.acted) {
            for _ in 0..5 {
                let failure = self.manager.page_events(self.tab_id, |e| e.failure);
                if failure == Some("BrowserDownloadApprovalRequired") {
                    return Err(BrowserRpcError::contextual(
                        "BrowserDownloadApprovalRequired",
                        "navigation",
                        true,
                    )
                    .at(self.tab_id));
                }
                tokio::time::sleep(POLL).await;
            }
        }
        let value = outcome
            .result
            .map_err(|failure| {
                let code = script_error_code(failure.code, &failure.message);
                BrowserRpcError::contextual(code, script_error_phase(code), true).at(self.tab_id)
            })?
            .unwrap_or(Value::Null);
        let size = value.to_string().len();
        if size > MAX_RESULT_BYTES {
            return Err(BrowserRpcError::contextual(
                "BrowserEvaluationResultTooLarge",
                "evaluate",
                true,
            )
            .at(self.tab_id));
        }
        Ok((value, size))
    }

    /// `browser_upload`: gives an `input[type=file]` the files.
    pub(crate) async fn upload(
        &self,
        uploads: Uploads<'_>,
        target: &Value,
        paths: &[String],
    ) -> Result<Value, BrowserRpcError> {
        let steps = upload_steps(target)
            .ok_or_else(|| BrowserRpcError::of("BrowserInvalidArguments").at(self.tab_id))?;
        let files = match uploads {
            Uploads::Workspace(root) => read_workspace_files(root, paths).await,
            Uploads::Sent(files) => decode_sent_files(files),
        }
        .map_err(|code| BrowserRpcError::of(code).at(self.tab_id))?;
        let refused = |refusal: Refusal| refusal.error(self.tab_id);
        let id = uuid::Uuid::new_v4().simple().to_string();
        let engine = base64::engine::general_purpose::STANDARD;
        for (index, file) in files.iter().enumerate() {
            for part in file.bytes.chunks(UPLOAD_PART_BYTES) {
                let part = json!({ "id": id, "index": index, "data": engine.encode(part) });
                self.ask(&format!("b.call('uploadPart',{part},{DIALOG_WINDOW_MS})"))
                    .await
                    .map_err(refused)?;
            }
        }
        let described: Vec<Value> = files
            .iter()
            .map(|file| json!({ "name": file.name, "type": file.mime }))
            .collect();
        let input = json!({ "steps": steps, "id": id, "files": described });
        let attached = self
            .act("upload", &input, ACTION_TIMEOUT_MS)
            .await
            .map_err(refused)?;
        if attached["count"].as_u64() != Some(files.len() as u64) {
            return Err(BrowserRpcError::of("BrowserInputUnsupported").at(self.tab_id));
        }
        let mut target = json!({});
        if let Some(name) = attached["name"].as_str().filter(|name| !name.is_empty()) {
            target["name"] = json!(truncate_utf8_bytes(name, 2_048));
        }
        let files: Vec<Value> = files
            .iter()
            .map(|f| json!({ "name": truncate_utf8_bytes(&f.name, 1_024), "byteLength": f.bytes.len() }))
            .collect();
        Ok(json!({ "tabId": self.tab_id, "target": target, "files": files }))
    }

    /// A small picture of what the page shows, for the panel's thumbnail.
    pub(crate) async fn thumbnail(&self) -> Option<Vec<u8>> {
        let webview = self.webview()?;
        let (send, receive) = tokio::sync::oneshot::channel();
        capture(&webview, false, send);
        let captured = tokio::time::timeout(self.left(), receive)
            .await
            .ok()?
            .ok()??;
        let shot = tokio::task::spawn_blocking(move || encode(shrink(captured))).await;
        Some(shot.ok()??.png)
    }

    /// The page's pixels as PNG.
    pub(crate) async fn screenshot(&self, full_page: bool) -> Result<Shot, BrowserRpcError> {
        let failed = |code| BrowserRpcError::contextual(code, "snapshot", false).at(self.tab_id);
        let page = self
            .retry(self.deadline, || self.state())
            .await
            .map_err(|refusal| refusal.error(self.tab_id))?;
        let Some(webview) = self.webview() else {
            return Err(failed("BrowserRuntimeDisconnected"));
        };
        // A document taller than a drawing surface can be is captured as far as it is shown.
        let scale = page["viewport"]["deviceScaleFactor"]
            .as_f64()
            .unwrap_or(1.0)
            .max(1.0);
        let tall = page["document"]["height"].as_f64().unwrap_or(0.0) * scale > 32_000.0;
        let whole = full_page && !tall && cfg!(target_os = "linux");
        let (send, receive) = tokio::sync::oneshot::channel();
        capture(&webview, whole, send);
        let captured = tokio::time::timeout(self.left(), receive)
            .await
            .map_err(|_| failed("BrowserTimeout"))?
            .ok()
            .flatten()
            .ok_or_else(|| failed("BrowserRuntimeDisconnected"))?;
        let shot = tokio::task::spawn_blocking(move || encode(captured))
            .await
            .ok()
            .flatten()
            .ok_or_else(|| failed("BrowserRuntimeDisconnected"))?;
        if shot.png.len() > MAX_BROWSER_SCREENSHOT_BYTES {
            return Err(BrowserRpcError::of("BrowserScreenshotTooLarge").at(self.tab_id));
        }
        Ok(Shot {
            full_page: whole,
            clipped: shot.clipped || (full_page && !whole),
            url: page["url"].as_str().unwrap_or_default().to_string(),
            ..shot
        })
    }
}

/// The document went away under a running script, so its result is unknown.
fn evaluation_gone(refusal: Refusal) -> Refusal {
    if refusal.code == "Missing" {
        return Refusal::new("BrowserEvaluationFailed");
    }
    refusal
}

/// A path, query, or fragment as an address on the page at `from`; anything else as it is.
fn from_page(from: &str, url: &str) -> String {
    if !url.starts_with(['/', '.', '?', '#']) {
        return url.to_string();
    }
    url::Url::parse(from)
        .and_then(|from| from.join(url))
        .map_or_else(|_| url.to_string(), String::from)
}

/// `to` when only its fragment differs from `from`, so no new document will load.
fn differs_in_fragment_only(from: &str, to: &str) -> Option<String> {
    let (from, mut to_bare) = (url::Url::parse(from).ok()?, url::Url::parse(to).ok()?);
    let target = to_bare.to_string();
    let mut from_bare = from.clone();
    to_bare.fragment()?;
    to_bare.set_fragment(None);
    from_bare.set_fragment(None);
    (from_bare == to_bare).then_some(target)
}

/// The contract code a failed script reports. Its message can hold page text, so only a code
/// leaves the host.
fn script_error_code(kind: &str, message: &str) -> &'static str {
    let thrown = message.strip_prefix("Error: ").unwrap_or(message);
    let named = thrown.split([':', ' ']).next().unwrap_or_default();
    if let Some(code) = BrowserRpcError::known_code(named) {
        return code;
    }
    match kind {
        "execution_timeout" | "cpu_limit_exceeded" => "BrowserTimeout",
        "runtime_error"
            if (message.starts_with("ReferenceError") && message.contains("is not defined"))
                || (message.starts_with("TypeError") && message.contains("not a function")) =>
        {
            "BrowserScriptApiUnavailable"
        }
        _ => "BrowserEvaluationFailed",
    }
}

fn script_error_phase(code: &str) -> &'static str {
    if code.starts_with("BrowserTarget") {
        "target"
    } else if code.starts_with("BrowserNavigation") {
        "navigation"
    } else {
        "evaluate"
    }
}

// ── page records ────────────────────────────────────────────────────────────

fn bounded(value: &Value, max: usize) -> Option<Value> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(|text| json!(truncate_utf8_bytes(text, max)))
}

fn timestamp(value: &Value) -> Option<Value> {
    let text = value.as_str()?;
    time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()?;
    Some(json!(text))
}

/// A console or network entry with only the contract's fields, each within its bounds.
fn clean_log_entry(raw: &Value) -> Option<Value> {
    let mut entry = json!({ "kind": raw["kind"], "timestamp": timestamp(&raw["timestamp"])? });
    match raw["kind"].as_str()? {
        "console" => {
            let level = raw["level"].as_str()?;
            if !["debug", "info", "log", "warn", "error", "exception"].contains(&level) {
                return None;
            }
            entry["level"] = json!(level);
            entry["text"] = bounded(&raw["text"], 4_096).unwrap_or(json!(""));
            for key in ["lineNumber", "columnNumber"] {
                if let Some(number) = raw[key].as_u64().filter(|n| *n <= 10_000_000) {
                    entry[key] = json!(number);
                }
            }
            if let Some(url) = bounded(&raw["url"], 8_192) {
                entry["url"] = url;
            }
        }
        "network" => {
            let phase = raw["phase"].as_str()?;
            if !["request", "response", "failure"].contains(&phase) {
                return None;
            }
            entry["phase"] = json!(phase);
            entry["requestId"] = bounded(&raw["requestId"], 256)?;
            entry["url"] = bounded(&raw["url"], 8_192)?;
            entry["method"] = bounded(&raw["method"], 32)?;
            if let Some(status) = raw["status"].as_u64().filter(|s| (100..=599).contains(s)) {
                entry["status"] = json!(status);
            }
            for (key, max) in [("mimeType", 256), ("errorText", 1_024)] {
                if let Some(text) = bounded(&raw[key], max) {
                    entry[key] = text;
                }
            }
            if let Some(ms) = raw["durationMs"].as_f64() {
                entry["durationMs"] = json!(ms.clamp(0.0, 3_600_000.0));
            }
        }
        _ => return None,
    }
    Some(entry)
}

pub(crate) fn clean_dialog(raw: &Value) -> Option<Value> {
    let kind = raw["kind"].as_str()?;
    if !["alert", "confirm", "prompt", "beforeunload"].contains(&kind) {
        return None;
    }
    let action = if kind == "alert" {
        "accepted"
    } else {
        "dismissed"
    };
    let mut dialog = json!({
        "kind": kind,
        "message": bounded(&raw["message"], 4_096).unwrap_or(json!("")),
        "action": action,
        "openedAt": timestamp(&raw["openedAt"])?,
    });
    if let Some(preset) = bounded(&raw["defaultPrompt"], 4_096) {
        dialog["defaultPrompt"] = preset;
    }
    Some(dialog)
}

// ── files ───────────────────────────────────────────────────────────────────

struct UploadFile {
    name: String,
    mime: String,
    bytes: Vec<u8>,
}

/// The upload target, a CSS selector or a semantic locator, as page lookup steps.
fn upload_steps(target: &Value) -> Option<Value> {
    if let Some(selector) = target["selector"].as_str() {
        return Some(json!([{ "by": "css", "value": selector }]));
    }
    let locator = &target["locator"];
    let exact = locator["exact"].as_bool().unwrap_or(false);
    let step = match locator["kind"].as_str()? {
        "role" => {
            let mut step = json!({ "by": "role", "role": locator["role"], "exact": exact });
            if locator["name"].is_string() {
                step["name"] = locator["name"].clone();
            }
            step
        }
        kind @ ("label" | "text" | "placeholder") => {
            json!({ "by": kind, "value": locator["text"].as_str()?, "exact": exact })
        }
        "testId" => {
            json!({ "by": "data-testid", "value": locator["value"].as_str()?, "exact": true })
        }
        _ => return None,
    };
    Some(json!([step]))
}

/// Where the files of `browser_upload` come from.
#[derive(Clone, Copy)]
pub(crate) enum Uploads<'a> {
    /// The agent's workspace on this computer.
    Workspace(Option<&'a str>),
    /// A connected host read them from the agent's workspace there.
    Sent(&'a [SentFile]),
}

#[derive(serde::Deserialize)]
pub(crate) struct SentFile {
    name: String,
    /// Base64.
    data: String,
}

fn decode_sent_files(files: &[SentFile]) -> Result<Vec<UploadFile>, &'static str> {
    const UNSUPPORTED: &str = "BrowserUploadFileUnsupported";
    let mut total = 0;
    files
        .iter()
        .map(|file| {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&file.data)
                .map_err(|_| UNSUPPORTED)?;
            total += bytes.len() as u64;
            let name = Path::new(&file.name).file_name().ok_or(UNSUPPORTED)?;
            if total > MAX_UPLOAD_BYTES {
                return Err(UNSUPPORTED);
            }
            Ok(UploadFile {
                name: name.to_string_lossy().into_owned(),
                mime: mime_guess::from_path(name)
                    .first_raw()
                    .unwrap_or_default()
                    .to_string(),
                bytes,
            })
        })
        .collect()
}

/// Reads the files, each a regular file that really lies inside the workspace.
async fn read_workspace_files(
    workspace_root: Option<&str>,
    paths: &[String],
) -> Result<Vec<UploadFile>, &'static str> {
    const UNSUPPORTED: &str = "BrowserUploadFileUnsupported";
    const OUTSIDE: &str = "BrowserUploadPathOutsideWorkspace";
    let root = workspace_root.ok_or("BrowserUploadWorkspaceUnavailable")?;
    let root = tokio::fs::canonicalize(root)
        .await
        .map_err(|_| "BrowserUploadWorkspaceUnavailable")?;
    let mut files = Vec::new();
    let mut total = 0;
    for path in paths {
        if Path::new(path).is_absolute() {
            return Err(OUTSIDE);
        }
        let real = tokio::fs::canonicalize(root.join(path))
            .await
            .map_err(|_| UNSUPPORTED)?;
        if real == root || !real.starts_with(&root) {
            return Err(OUTSIDE);
        }
        let status = tokio::fs::metadata(&real).await.map_err(|_| UNSUPPORTED)?;
        total += status.len();
        if !status.is_file() || total > MAX_UPLOAD_BYTES {
            return Err(UNSUPPORTED);
        }
        files.push(UploadFile {
            // The page sees the name the agent asked for, as a file picker would give it.
            name: Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .ok_or(UNSUPPORTED)?,
            mime: mime_guess::from_path(&real)
                .first_raw()
                .unwrap_or_default()
                .to_string(),
            bytes: tokio::fs::read(&real).await.map_err(|_| UNSUPPORTED)?,
        });
    }
    Ok(files)
}

// ── pixels ──────────────────────────────────────────────────────────────────

#[derive(Default)]
pub(crate) struct Shot {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub clipped: bool,
    pub full_page: bool,
    pub url: String,
}

/// What a platform's capture hands over.
#[allow(dead_code)] // Each platform hands over one of them.
enum Captured {
    /// Premultiplied native-endian ARGB rows, as Cairo stores them.
    Argb {
        width: u32,
        height: u32,
        stride: usize,
        data: Vec<u8>,
    },
    Png(Vec<u8>),
}

/// Halves the picture until it is at most `THUMBNAIL_WIDTH` pixels wide.
fn shrink(captured: Captured) -> Captured {
    let Captured::Argb {
        mut width,
        mut height,
        mut stride,
        mut data,
    } = captured
    else {
        return captured;
    };
    while width > THUMBNAIL_WIDTH && height > 1 {
        let (to_width, to_height) = (width / 2, height / 2);
        let mut half = Vec::with_capacity((to_width * to_height * 4) as usize);
        for y in 0..to_height as usize {
            for x in 0..to_width as usize {
                let at = y * 2 * stride + x * 8;
                for channel in at..at + 4 {
                    let sum: u32 = [channel, channel + 4, channel + stride, channel + stride + 4]
                        .iter()
                        .map(|byte| u32::from(data[*byte]))
                        .sum();
                    half.push((sum / 4) as u8);
                }
            }
        }
        (width, height, stride, data) = (to_width, to_height, to_width as usize * 4, half);
    }
    Captured::Argb {
        width,
        height,
        stride,
        data,
    }
}

fn encode(captured: Captured) -> Option<Shot> {
    match captured {
        Captured::Png(png) => {
            let (width, height) = crate::browser::parse_png_dimensions(&png)?;
            Some(Shot {
                clipped: width > MAX_IMAGE_WIDTH || height > MAX_IMAGE_HEIGHT,
                width: width.min(MAX_IMAGE_WIDTH),
                height: height.min(MAX_IMAGE_HEIGHT),
                png,
                ..Shot::default()
            })
        }
        Captured::Argb {
            width: full_width,
            height: full_height,
            stride,
            data,
        } => {
            let width = full_width.min(MAX_IMAGE_WIDTH);
            let height = full_height.min(MAX_IMAGE_HEIGHT);
            let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
            for row in data.chunks(stride).take(height as usize) {
                for pixel in row.chunks_exact(4).take(width as usize) {
                    let argb = u32::from_ne_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]);
                    // A page without a background shows white.
                    let rest = 255 - (argb >> 24);
                    for shift in [16, 8, 0] {
                        rgb.push((((argb >> shift) & 0xff) + rest).min(255) as u8);
                    }
                }
            }
            let mut png = Vec::new();
            let mut encoder = png::Encoder::new(&mut png, width, height);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().ok()?.write_image_data(&rgb).ok()?;
            Some(Shot {
                png,
                width,
                height,
                clipped: width < full_width || height < full_height,
                ..Shot::default()
            })
        }
    }
}

type Reply<T> = tokio::sync::oneshot::Sender<Option<T>>;

/// Answers once; dropping it unanswered means the platform refused.
fn once<T: Send + 'static>(reply: Reply<T>) -> impl Fn(Option<T>) + Send + Clone + 'static {
    let slot = Arc::new(Mutex::new(Some(reply)));
    move |answer| {
        if let Some(reply) = slot.lock().ok().and_then(|mut slot| slot.take()) {
            let _ = reply.send(answer);
        }
    }
}

#[cfg(target_os = "linux")]
#[allow(deprecated)] // `evaluate_javascript` needs a newer WebKitGTK than the app requires.
fn run_script(webview: &tauri::Webview, script: String, reply: Reply<String>) {
    use webkit2gtk::WebViewExt as _;
    let answer = once(reply);
    // `Webview::eval_with_callback` drops the callback until the first load has finished.
    let _ = webview.with_webview(move |platform| {
        platform.inner().run_javascript(
            &script,
            None::<&webkit2gtk::gio::Cancellable>,
            move |result| {
                let value = result.ok().and_then(|result| result.js_value());
                answer(
                    value
                        .and_then(|value| javascriptcore::ValueExt::to_json(&value, 0))
                        .map(|json| json.to_string()),
                );
            },
        );
    });
}

#[cfg(not(target_os = "linux"))]
fn run_script(webview: &tauri::Webview, script: String, reply: Reply<String>) {
    let answer = once(reply);
    let _ = webview.eval_with_callback(script, move |json| answer(Some(json)));
}

#[cfg(target_os = "linux")]
fn capture(webview: &tauri::Webview, whole: bool, reply: Reply<Captured>) {
    use webkit2gtk::{SnapshotOptions, SnapshotRegion, WebViewExt as _};
    let answer = once(reply);
    let region = if whole {
        SnapshotRegion::FullDocument
    } else {
        SnapshotRegion::Visible
    };
    let _ = webview.with_webview(move |platform| {
        platform.inner().snapshot(
            region,
            SnapshotOptions::NONE,
            None::<&webkit2gtk::gio::Cancellable>,
            move |surface| answer(surface.ok().and_then(surface_pixels)),
        );
    });
}

#[cfg(target_os = "linux")]
fn surface_pixels(surface: gtk::cairo::Surface) -> Option<Captured> {
    let mut image = gtk::cairo::ImageSurface::try_from(surface).ok()?;
    let (width, height) = (image.width(), image.height());
    let stride = usize::try_from(image.stride()).ok()?;
    image.flush();
    let data = image.data().ok()?.to_vec();
    Some(Captured::Argb {
        width: u32::try_from(width).ok().filter(|w| *w > 0)?,
        height: u32::try_from(height).ok().filter(|h| *h > 0)?,
        stride,
        data,
    })
}

#[cfg(target_os = "windows")]
fn capture(webview: &tauri::Webview, _whole: bool, reply: Reply<Captured>) {
    let answer = once(reply);
    let _ = webview.with_webview(move |platform| {
        use webview2_com::CapturePreviewCompletedHandler;
        use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG;
        use windows::Win32::Foundation::HGLOBAL;
        use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
        let Ok(core) = (unsafe { platform.controller().CoreWebView2() }) else {
            return answer(None);
        };
        let Ok(stream) = (unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) }) else {
            return answer(None);
        };
        let written = stream.clone();
        let done = answer.clone();
        let handler = CapturePreviewCompletedHandler::create(Box::new(move |result| {
            done(result.ok().and_then(|()| read_stream(&written)).map(Captured::Png));
            Ok(())
        }));
        let started = unsafe {
            core.CapturePreview(
                COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                &stream,
                &handler,
            )
        };
        if started.is_err() {
            answer(None);
        }
    });
}

#[cfg(target_os = "windows")]
fn read_stream(stream: &windows::Win32::System::Com::IStream) -> Option<Vec<u8>> {
    use windows::Win32::System::Com::{STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET};
    let mut stat = STATSTG::default();
    unsafe {
        stream.Seek(0, STREAM_SEEK_SET, None).ok()?;
        stream.Stat(&mut stat, STATFLAG_NONAME).ok()?;
    }
    let size = usize::try_from(stat.cbSize).ok()?;
    if size == 0 || size > MAX_BROWSER_SCREENSHOT_BYTES {
        return None;
    }
    let mut bytes = vec![0u8; size];
    let mut total = 0;
    while total < size {
        let mut read = 0u32;
        let left = u32::try_from(size - total).ok()?;
        let target = bytes[total..].as_mut_ptr().cast();
        if unsafe { stream.Read(target, left, Some(&mut read)) }.is_err() || read == 0 {
            return None;
        }
        total += read as usize;
    }
    Some(bytes)
}

/// WKWebView's snapshot API is not wired up: the caller reports that nothing was captured.
#[cfg(target_os = "macos")]
fn capture(_webview: &tauri::Webview, _whole: bool, reply: Reply<Captured>) {
    let _ = reply.send(None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_failures_become_contract_codes_without_page_text() {
        for (kind, message, code) in [
            (
                "runtime_error",
                "Error: BrowserTargetAmbiguous",
                "BrowserTargetAmbiguous",
            ),
            (
                "runtime_error",
                "Error: BrowserEvaluationFailed: secret page text",
                "BrowserEvaluationFailed",
            ),
            (
                "runtime_error",
                "ReferenceError: document is not defined",
                "BrowserScriptApiUnavailable",
            ),
            (
                "runtime_error",
                "TypeError: not a function",
                "BrowserScriptApiUnavailable",
            ),
            (
                "execution_timeout",
                "Execution timed out after 5ms.",
                "BrowserTimeout",
            ),
            ("code_invalid", "SyntaxError: x", "BrowserEvaluationFailed"),
            ("runtime_error", "Error: Missing", "BrowserEvaluationFailed"),
        ] {
            assert_eq!(script_error_code(kind, message), code, "{message}");
        }
    }

    #[test]
    fn only_a_changed_fragment_keeps_the_document() {
        let from = "http://localhost:3000/a?b=1#x";
        assert_eq!(
            differs_in_fragment_only(from, "http://localhost:3000/a?b=1#y").as_deref(),
            Some("http://localhost:3000/a?b=1#y")
        );
        assert!(differs_in_fragment_only(from, "http://localhost:3000/a?b=1").is_none());
        assert!(differs_in_fragment_only(from, "http://localhost:3000/b#y").is_none());
        assert_eq!(from_page(from, "/c"), "http://localhost:3000/c");
        assert_eq!(from_page(from, "example.com"), "example.com");
    }

    #[test]
    fn page_records_keep_only_bounded_contract_fields() {
        let at = "2026-12-22T10:00:00.000Z";
        let console = clean_log_entry(&json!({
            "kind": "console", "level": "error", "text": "x".repeat(9_000),
            "timestamp": at, "lineNumber": 3, "extra": "gone",
        }))
        .unwrap();
        assert_eq!(console["text"].as_str().unwrap().len(), 4_096);
        assert_eq!(console["lineNumber"], 3);
        assert!(console.get("extra").is_none());
        let network = clean_log_entry(&json!({
            "kind": "network", "phase": "response", "requestId": "a-1", "url": "http://x/",
            "method": "GET", "status": 0, "timestamp": at,
        }))
        .unwrap();
        assert!(network.get("status").is_none());
        for bad in [
            json!({ "kind": "console", "level": "loud", "timestamp": at }),
            json!({ "kind": "console", "level": "log", "timestamp": "yesterday" }),
            json!({ "kind": "other", "timestamp": at }),
        ] {
            assert!(clean_log_entry(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn cairo_pixels_become_a_cropped_png_over_white() {
        // One opaque red pixel and one transparent pixel per row, with row padding.
        let row = [0xffff_0000u32, 0, 0xdead_beef]
            .iter()
            .flat_map(|pixel| pixel.to_ne_bytes());
        let data: Vec<u8> = row.clone().chain(row).collect();
        let shot = encode(Captured::Argb {
            width: 2,
            height: 2,
            stride: 12,
            data,
        })
        .unwrap();
        assert_eq!((shot.width, shot.height, shot.clipped), (2, 2, false));
        let mut reader = png::Decoder::new(std::io::Cursor::new(&shot.png))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut pixels).unwrap();
        assert_eq!(&pixels[..6], &[255, 0, 0, 255, 255, 255]);
    }

    #[test]
    fn wide_pictures_are_halved() {
        let pixel = 0xff10_2030u32.to_ne_bytes();
        let small = shrink(Captured::Argb {
            width: THUMBNAIL_WIDTH * 2,
            height: 2,
            stride: THUMBNAIL_WIDTH as usize * 8,
            data: pixel.repeat(THUMBNAIL_WIDTH as usize * 4),
        });
        let shot = encode(small).unwrap();
        assert_eq!((shot.width, shot.height), (THUMBNAIL_WIDTH, 1));
    }

    #[cfg(unix)]
    #[test]
    fn files_sent_by_a_host_keep_only_their_name() {
        let sent = |name: &str, data: &str| SentFile {
            name: name.into(),
            data: data.into(),
        };
        let files = decode_sent_files(&[sent("../../a.txt", "aGk=")]).unwrap();
        assert_eq!(files[0].name, "a.txt");
        assert_eq!(files[0].mime, "text/plain");
        assert_eq!(files[0].bytes, b"hi");
        for bad in [sent("a.txt", "not base64!"), sent("..", "aGk=")] {
            assert!(decode_sent_files(&[bad]).is_err());
        }
    }

    #[tokio::test]
    async fn uploads_stay_inside_the_workspace() {
        let base = std::env::temp_dir().join(format!("saint-upload-{}", uuid::Uuid::new_v4()));
        let root = base.join("ws");
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::write(root.join("dir/a.txt"), "hello").unwrap();
        std::fs::write(base.join("secret"), "no").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join("secret"), root.join("link")).unwrap();
        let read = |path: &str| {
            let (root, path) = (root.to_string_lossy().into_owned(), path.to_string());
            async move { read_workspace_files(Some(&root), &[path]).await }
        };
        let files = read("dir/a.txt").await.unwrap();
        assert_eq!(
            (files[0].name.as_str(), files[0].mime.as_str()),
            ("a.txt", "text/plain")
        );
        let absolute = base.join("secret").to_string_lossy().into_owned();
        for (path, code) in [
            #[cfg(unix)]
            ("link", "BrowserUploadPathOutsideWorkspace"),
            ("../secret", "BrowserUploadPathOutsideWorkspace"),
            (absolute.as_str(), "BrowserUploadPathOutsideWorkspace"),
            ("dir", "BrowserUploadFileUnsupported"),
            ("missing", "BrowserUploadFileUnsupported"),
        ] {
            assert_eq!(read(path).await.err(), Some(code), "{path}");
        }
        assert_eq!(
            read_workspace_files(None, &["a".into()]).await.err(),
            Some("BrowserUploadWorkspaceUnavailable")
        );
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn scripts_reach_the_page_only_through_host_calls() {
        let calls = Mutex::new(Vec::new());
        let outcome = saint_script::execute(
            script_host("http://localhost:3000/"),
            r#"
            const row = page.getByRole("row", { name: /ada/i }).filter({ hasText: "Lovelace" });
            await human.click(row.getByRole("button", { name: "Edit", exact: true }));
            await human.scroll(0, 800);
            await human.scroll("main", 300);
            await human.scroll({ dy: -50 });
            const lost = await (async () => human.scroll({ top: 9 }))().catch(() => "refused");
            await page.waitForURL("**/people/*");
            const title = await page.evaluate(() => document.title);
            return { lost, title, url: page.url(), bare: typeof document, count: await page.locator("css=li >> text=x").count() };
            "#
            .to_string(),
            Limits::default(),
            |request| {
                calls.lock().unwrap().push((request.method.clone(), request.args.clone()));
                async move {
                    Ok(Some(match request.method.as_str() {
                        "evaluate" => json!({ "value": "People" }),
                        "read" => json!({ "value": 2 }),
                        "waitForURL" => json!({ "url": "http://localhost:3000/people/7" }),
                        _ => json!({}),
                    }))
                }
            },
        )
        .await;
        assert_eq!(
            outcome.result.unwrap().unwrap(),
            json!({ "lost": "refused", "title": "People", "url": "http://localhost:3000/people/7", "bare": "undefined", "count": 2 })
        );
        let calls = calls.into_inner().unwrap();
        assert_eq!(calls[0].0, "act");
        assert_eq!(
            calls[0].1["input"]["steps"],
            json!([
                { "by": "role", "role": "row", "name": { "source": "ada", "flags": "i" } },
                { "by": "filter", "hasText": "Lovelace" },
                { "by": "role", "role": "button", "name": "Edit", "exact": true },
            ])
        );
        let scrolled = |call: usize| (&calls[call].1["input"]["dx"], &calls[call].1["input"]["dy"]);
        assert_eq!(scrolled(1), (&json!(0), &json!(800)));
        assert_eq!(scrolled(2), (&json!(0), &json!(300)));
        assert_eq!(scrolled(3), (&json!(0), &json!(-50)));
        let glob = regex::Regex::new(calls[4].1["url"]["source"].as_str().unwrap()).unwrap();
        assert!(glob.is_match("http://localhost:3000/people/7"));
        assert!(!glob.is_match("http://localhost:3000/people/7/edit"));
        assert_eq!(calls[5].1["fn"], "(() => document.title)");
    }
}
