//! Native 100% Rust V8 Inspector (CDP) debugger implementing `editor.debug.start`,
//! `editor.debug.action`, and `editor.debug.poll` over `tokio-tungstenite`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Child,
    sync::{mpsc, oneshot, Mutex},
};
use tokio_tungstenite::tungstenite::Message as WsMsg;
use uuid::Uuid;

use crate::{http_native::resolve_contained_path, rpc_ws::RpcError};

const CONNECTION_ID: &str = "root";

type CdpReplyTx = oneshot::Sender<Result<Value, String>>;
type CdpCommand = (u64, String, Value, Option<CdpReplyTx>);

#[derive(Debug, Clone)]
struct StoredCallFrame {
    call_frame_id: String,
    function_name: String,
    script_id: String,
    line_zero_based: u64,
    col_zero_based: u64,
    scope_chain: Vec<(String, String)>,
}

struct SessionInner {
    cwd: PathBuf,
    program_name: String,
    sequence: u64,
    terminated: bool,
    events: Vec<Value>,
    event_units: usize,
    scripts: HashMap<String, String>,
    call_frames: Vec<StoredCallFrame>,
    var_refs: HashMap<u64, String>,
    next_var_ref: u64,
    breakpoint_ids_by_file: HashMap<String, Vec<String>>,
    initial_breakpoints: Vec<(String, u64)>,
    stop_on_entry: bool,
    handled_entry_pause: bool,
    ready_for_auto_resume: bool,
    pending_entry_pause: bool,
    cdp_tx: mpsc::UnboundedSender<CdpCommand>,
    next_cdp_id: AtomicU64,
    child: Option<Child>,
}

impl SessionInner {
    fn push_event(
        &mut self,
        event: &str,
        text: &str,
        thread_id: Option<u64>,
        exit_code: Option<i32>,
    ) {
        let execution = |kind: &str| matches!(kind, "stopped" | "continued" | "terminated");
        if execution(event) {
            self.events.retain(|item| {
                if execution(item["event"].as_str().unwrap_or_default()) {
                    self.event_units -= item["text"]
                        .as_str()
                        .unwrap_or_default()
                        .encode_utf16()
                        .count();
                    false
                } else {
                    true
                }
            });
        }
        let mut units = 0;
        let text: String = text
            .chars()
            .take_while(|c| {
                if units + c.len_utf16() > 16_384 {
                    return false;
                }
                units += c.len_utf16();
                true
            })
            .collect();
        self.event_units += units;
        self.sequence += 1;
        let mut obj = json!({
            "id": self.sequence,
            "connectionId": CONNECTION_ID,
            "event": event,
            "text": text,
        });
        if let Some(tid) = thread_id {
            obj["threadId"] = json!(tid);
        }
        if let Some(code) = exit_code {
            obj["exitCode"] = json!(code);
        }
        self.events.push(obj);
        while self.events.len() > 500 || self.event_units > 512_000 {
            let index = usize::from(execution(
                self.events[0]["event"].as_str().unwrap_or_default(),
            ));
            let removed = self.events.remove(index);
            self.event_units -= removed["text"]
                .as_str()
                .unwrap_or_default()
                .encode_utf16()
                .count();
        }
    }

    fn normalize_path_str(p: &Path) -> String {
        let canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let raw = canon.to_string_lossy().replace('\\', "/");
        raw.strip_prefix("//?/").unwrap_or(&raw).to_string()
    }

    fn url_to_relative_and_name(&self, url: &str) -> (Option<String>, String) {
        let stripped = url.strip_prefix("file://").unwrap_or(url);
        #[cfg(windows)]
        let stripped = stripped.strip_prefix('/').unwrap_or(stripped);
        let decoded = stripped
            .replace("%20", " ")
            .replace("%3A", ":")
            .replace("%3a", ":");
        let p = Path::new(&decoded);
        let norm_cwd = Self::normalize_path_str(&self.cwd);
        let norm_p = Self::normalize_path_str(p);
        let source_name = Path::new(&norm_p)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(url)
            .to_string();
        let prefix = if norm_cwd.ends_with('/') {
            norm_cwd.clone()
        } else {
            format!("{norm_cwd}/")
        };
        #[cfg(windows)]
        let rel = if norm_p
            .to_ascii_lowercase()
            .starts_with(&prefix.to_ascii_lowercase())
        {
            Some(norm_p[prefix.len()..].to_string())
        } else {
            None
        };
        #[cfg(not(windows))]
        let rel = norm_p.strip_prefix(&prefix).map(ToString::to_string);
        if let Some(r) = rel {
            if !r.is_empty() {
                return (Some(r), source_name);
            }
        }
        (None, source_name)
    }

    fn is_initial_bp_match(&self, top: &StoredCallFrame) -> bool {
        let line1 = top.line_zero_based + 1;
        let url = self
            .scripts
            .get(&top.script_id)
            .cloned()
            .unwrap_or_default();
        let (rel, _) = self.url_to_relative_and_name(&url);
        let Some(r) = rel else {
            return false;
        };
        let norm_r = r.replace('\\', "/");
        self.initial_breakpoints.iter().any(|(br, bl)| {
            if *bl != line1 {
                return false;
            }
            let norm_br = br.replace('\\', "/");
            if cfg!(windows) {
                norm_br.eq_ignore_ascii_case(&norm_r)
            } else {
                norm_br == norm_r
            }
        })
    }

    fn file_url_for_rel(&self, rel: &str) -> String {
        let abs = resolve_contained_path(&self.cwd, rel).unwrap_or_else(|_| self.cwd.join(rel));
        let s = Self::normalize_path_str(&abs).replace(' ', "%20");
        if s.starts_with('/') {
            format!("file://{s}")
        } else {
            format!("file:///{s}")
        }
    }
}

struct OwnedSession {
    inner: Arc<Mutex<SessionInner>>,
    // Dropping the owner also cancels the pump if initialization was interrupted.
    _lifetime: oneshot::Sender<()>,
}

#[derive(Clone, Default)]
pub struct EditorDebugRuntime {
    sessions: Arc<Mutex<HashMap<String, OwnedSession>>>,
}

impl EditorDebugRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    async fn owned(&self, id: &str) -> Result<Arc<Mutex<SessionInner>>, RpcError> {
        self.sessions
            .lock()
            .await
            .get(id)
            .map(|s| s.inner.clone())
            .ok_or_else(|| {
                RpcError::exception(
                    "Error",
                    "The debug session is not available to this connection.",
                )
            })
    }

    async fn send_cdp(
        session: &Arc<Mutex<SessionInner>>,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        let (tx, id) = {
            let s = session.lock().await;
            let id = s.next_cdp_id.fetch_add(1, Ordering::Relaxed) + 1;
            (s.cdp_tx.clone(), id)
        };
        let (resp_tx, resp_rx) = oneshot::channel();
        tx.send((id, method.to_string(), params, Some(resp_tx)))
            .map_err(|_| RpcError::new("Debugger transport is closed."))?;
        match tokio::time::timeout(std::time::Duration::from_secs(10), resp_rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(msg))) => Err(RpcError::new(msg)),
            Ok(Err(_)) => Err(RpcError::new("Debugger closed before replying.")),
            Err(_) => Err(RpcError::new(format!(
                "Debugger request timed out: {method}"
            ))),
        }
    }

    pub async fn start(&self, payload: Value) -> Result<Value, RpcError> {
        let cwd_str = payload
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| RpcError::new("Missing debug cwd."))?;
        let program = payload
            .get("program")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| RpcError::new("Missing debug program."))?;
        let stop_on_entry = payload
            .get("stopOnEntry")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let args: Vec<String> = payload
            .get("args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let breakpoints: Vec<(String, u64, Option<String>)> = payload
            .get("breakpoints")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|bp| {
                        let rel = bp.get("relativePath")?.as_str()?.to_string();
                        let line = bp.get("line")?.as_u64()?;
                        let cond = bp
                            .get("condition")
                            .and_then(Value::as_str)
                            .map(ToString::to_string);
                        Some((rel, line, cond))
                    })
                    .collect()
            })
            .unwrap_or_default();

        let cwd = PathBuf::from(cwd_str);
        if program.split(['/', '\\']).any(|s| s == ".git" || s == "..") {
            return Err(RpcError::exception(
                "Error",
                "Expected a workspace-relative debug source.",
            ));
        }
        let target_path = resolve_contained_path(&cwd, program).map_err(RpcError::new)?;
        let metadata = target_path.metadata().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                RpcError::exception(
                    "Error",
                    format!(
                        "ENOENT: no such file or directory, realpath '{}'",
                        cwd.join(program).display()
                    ),
                )
            } else {
                RpcError::exception("Error", error.to_string())
            }
        })?;
        if !metadata.is_file() {
            return Err(RpcError::new(format!(
                "Debug program is not a file: {program}"
            )));
        }
        let program_name = target_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(program)
            .to_string();

        let target_arg = SessionInner::normalize_path_str(&target_path);
        let mut cmd = crate::provider_runtime::build_spawn_command(Path::new("node"));
        cmd.arg("--inspect-brk=127.0.0.1:0")
            .arg(&target_arg)
            .args(&args)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let (mut child, tree) = saint_providers::process_tree::spawn(&mut cmd)
            .map_err(|e| RpcError::new(format!("Failed to launch Node debugger: {e}")))?;
        let stdout = child.stdout.take();
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| RpcError::new("Failed to capture debugger stderr."))?;

        let mut stderr_reader = BufReader::new(stderr).lines();
        let ws_url = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Ok(Some(line)) = stderr_reader.next_line().await {
                if let Some(pos) = line.find("ws://127.0.0.1:") {
                    return Ok(line[pos..].trim().to_string());
                }
            }
            Err(RpcError::new(
                "Node inspector did not report a WebSocket URL.",
            ))
        })
        .await
        .map_err(|_| RpcError::new("Timed out waiting for Node inspector URL."))??;

        let (ws_stream, _) = tokio_tungstenite::connect_async(&ws_url)
            .await
            .map_err(|e| RpcError::new(format!("Failed to connect to Node inspector: {e}")))?;

        let (cdp_tx, mut cdp_rx) = mpsc::unbounded_channel::<CdpCommand>();

        let session_id = format!("dbg-{}", Uuid::new_v4());
        let initial_bp_pairs: Vec<(String, u64)> = breakpoints
            .iter()
            .map(|(r, l, _)| (r.clone(), *l))
            .collect();

        let session = Arc::new(Mutex::new(SessionInner {
            cwd: cwd.clone(),
            program_name: program_name.clone(),
            sequence: 0,
            terminated: false,
            events: Vec::new(),
            event_units: 0,
            scripts: HashMap::new(),
            call_frames: Vec::new(),
            var_refs: HashMap::new(),
            next_var_ref: 1,
            breakpoint_ids_by_file: HashMap::new(),
            initial_breakpoints: initial_bp_pairs,
            stop_on_entry,
            handled_entry_pause: false,
            ready_for_auto_resume: false,
            pending_entry_pause: false,
            cdp_tx: cdp_tx.clone(),
            next_cdp_id: AtomicU64::new(0),
            child: Some(child),
        }));

        {
            let mut s = session.lock().await;
            s.push_event("ready", "Debugger attached", Some(1), None);
        }

        // Stream child stdout into debug output events.
        if let Some(child_out) = stdout {
            let out_sess = session.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(child_out).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let mut s = out_sess.lock().await;
                    s.push_event("output", &format!("{line}\n"), None, None);
                }
            });
        }
        // Drain remaining stderr into output events.
        {
            let err_sess = session.clone();
            tokio::spawn(async move {
                while let Ok(Some(line)) = stderr_reader.next_line().await {
                    if !line.contains("Debugger attached.")
                        && !line.contains("Waiting for the debugger")
                    {
                        let mut s = err_sess.lock().await;
                        s.push_event("output", &format!("{line}\n"), None, None);
                    }
                }
            });
        }

        // CDP WebSocket pump task.
        let pump_sess = session.clone();
        let (lifetime, mut closed) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let _tree = tree;
            let (mut ws_write, mut ws_read) = ws_stream.split();
            let mut pending: HashMap<u64, oneshot::Sender<Result<Value, String>>> = HashMap::new();

            loop {
                tokio::select! {
                    _ = &mut closed => break,
                    Some((id, method, params, reply)) = cdp_rx.recv() => {
                        if let Some(tx) = reply {
                            pending.insert(id, tx);
                        }
                        let msg = json!({ "id": id, "method": method, "params": params }).to_string();
                        if ws_write.send(WsMsg::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                    incoming = ws_read.next() => {
                        let Some(Ok(frame)) = incoming else {
                            break;
                        };
                        let WsMsg::Text(text) = frame else {
                            continue;
                        };
                        let Ok(val) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        if let Some(id) = val.get("id").and_then(Value::as_u64) {
                            if let Some(tx) = pending.remove(&id) {
                                if let Some(err) = val.get("error") {
                                    let msg = err.get("message").and_then(Value::as_str).unwrap_or("CDP error").to_string();
                                    let _ = tx.send(Err(msg));
                                } else {
                                    let _ = tx.send(Ok(val.get("result").cloned().unwrap_or_else(|| json!({}))));
                                }
                            }
                            continue;
                        }
                        let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                        let params = val.get("params").cloned().unwrap_or_else(|| json!({}));
                        match method {
                            "Debugger.scriptParsed" => {
                                if let (Some(sid), Some(url)) = (
                                    params.get("scriptId").and_then(Value::as_str),
                                    params.get("url").and_then(Value::as_str),
                                ) {
                                    if !url.is_empty() {
                                        let to_bind: Vec<(u64, u64)> = {
                                            let mut s = pump_sess.lock().await;
                                            s.scripts.insert(sid.to_string(), url.to_string());
                                            let (rel, _) = s.url_to_relative_and_name(url);
                                            if let Some(r) = rel {
                                                let norm_r = r.replace('\\', "/");
                                                s.initial_breakpoints
                                                    .iter()
                                                    .filter(|(br, _)| {
                                                        let norm_br = br.replace('\\', "/");
                                                        if cfg!(windows) {
                                                            norm_br.eq_ignore_ascii_case(&norm_r)
                                                        } else {
                                                            norm_br == norm_r
                                                        }
                                                    })
                                                    .map(|(_, line)| {
                                                        let cdp_id = s.next_cdp_id.fetch_add(1, Ordering::Relaxed) + 1;
                                                        (cdp_id, line.saturating_sub(1))
                                                    })
                                                    .collect()
                                            } else {
                                                Vec::new()
                                            }
                                        };
                                        for (cdp_id, line_zero) in to_bind {
                                            let msg = json!({
                                                "id": cdp_id,
                                                "method": "Debugger.setBreakpoint",
                                                "params": {
                                                    "location": {
                                                        "scriptId": sid,
                                                        "lineNumber": line_zero,
                                                    }
                                                }
                                            })
                                            .to_string();
                                            let _ = ws_write.send(WsMsg::Text(msg.into())).await;
                                        }
                                    }
                                }
                            }
                            "Debugger.paused" => {
                                let reason = params.get("reason").and_then(Value::as_str).unwrap_or("pause");
                                let frames: Vec<StoredCallFrame> = params
                                    .get("callFrames")
                                    .and_then(Value::as_array)
                                    .map(|arr| {
                                        arr.iter()
                                            .map(|cf| {
                                                let scope_chain = cf
                                                    .get("scopeChain")
                                                    .and_then(Value::as_array)
                                                    .map(|sc| {
                                                        sc.iter()
                                                            .filter_map(|s| {
                                                                let kind = s.get("type")?.as_str()?;
                                                                if kind == "global" {
                                                                    return None;
                                                                }
                                                                let oid = s.pointer("/object/objectId")?.as_str()?;
                                                                let label = s
                                                                    .get("name")
                                                                    .and_then(Value::as_str)
                                                                    .filter(|n| !n.is_empty())
                                                                    .unwrap_or(kind);
                                                                Some((label.to_string(), oid.to_string()))
                                                            })
                                                            .collect()
                                                    })
                                                    .unwrap_or_default();
                                                StoredCallFrame {
                                                    call_frame_id: cf.get("callFrameId").and_then(Value::as_str).unwrap_or("").to_string(),
                                                    function_name: cf
                                                        .get("functionName")
                                                        .and_then(Value::as_str)
                                                        .filter(|s| !s.is_empty())
                                                        .unwrap_or("(anonymous)")
                                                        .to_string(),
                                                    script_id: cf.pointer("/location/scriptId").and_then(Value::as_str).unwrap_or("").to_string(),
                                                    line_zero_based: cf.pointer("/location/lineNumber").and_then(Value::as_u64).unwrap_or(0),
                                                    col_zero_based: cf.pointer("/location/columnNumber").and_then(Value::as_u64).unwrap_or(0),
                                                    scope_chain,
                                                }
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();

                                let has_hit_bps = params
                                    .get("hitBreakpoints")
                                    .and_then(Value::as_array)
                                    .is_some_and(|a| !a.is_empty());
                                let auto_resume = {
                                    let mut s = pump_sess.lock().await;
                                    s.call_frames = frames.clone();
                                    s.var_refs.clear();
                                    let is_first = !s.handled_entry_pause;
                                    s.handled_entry_pause = true;
                                    if is_first && !s.stop_on_entry {
                                        if !s.ready_for_auto_resume {
                                            s.pending_entry_pause = true;
                                            false
                                        } else {
                                            let hit_user_bp = has_hit_bps
                                                || frames.first().is_some_and(|top| s.is_initial_bp_match(top));
                                            if hit_user_bp {
                                                s.push_event("stopped", reason, Some(1), None);
                                                false
                                            } else {
                                                true
                                            }
                                        }
                                    } else {
                                        s.push_event("stopped", reason, Some(1), None);
                                        false
                                    }
                                };

                                if auto_resume {
                                    let resume_id = {
                                        let s = pump_sess.lock().await;
                                        s.next_cdp_id.fetch_add(1, Ordering::Relaxed) + 1
                                    };
                                    let msg = json!({ "id": resume_id, "method": "Debugger.resume", "params": {} }).to_string();
                                    let _ = ws_write.send(WsMsg::Text(msg.into())).await;
                                }
                            }
                            "Debugger.resumed" => {
                                let mut s = pump_sess.lock().await;
                                s.call_frames.clear();
                                s.push_event("continued", "continued", Some(1), None);
                            }
                            "Runtime.consoleAPICalled" => {
                                let line = params
                                    .get("args")
                                    .and_then(Value::as_array)
                                    .map(|a| {
                                        a.iter()
                                            .map(format_remote_object)
                                            .collect::<Vec<_>>()
                                            .join(" ")
                                    })
                                    .unwrap_or_default();
                                if !line.is_empty() {
                                    let mut s = pump_sess.lock().await;
                                    s.push_event("output", &format!("{line}\n"), None, None);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }

            let mut s = pump_sess.lock().await;
            if let Some(mut ch) = s.child.take() {
                let _ = ch.kill().await;
            }
            if !s.terminated {
                s.terminated = true;
                s.push_event("terminated", "Debug session ended", None, Some(0));
            }
        });

        // Initialize CDP debugger & set initial breakpoints before releasing --inspect-brk.
        Self::send_cdp(&session, "Runtime.enable", json!({})).await?;
        Self::send_cdp(&session, "Debugger.enable", json!({})).await?;

        for (rel, line, cond) in breakpoints {
            let file_url = { session.lock().await.file_url_for_rel(&rel) };
            let mut bp_params = json!({
                "lineNumber": line.saturating_sub(1),
                "url": file_url,
            });
            if let Some(c) = cond {
                if !c.is_empty() {
                    bp_params["condition"] = json!(c);
                }
            }
            if let Ok(res) =
                Self::send_cdp(&session, "Debugger.setBreakpointByUrl", bp_params).await
            {
                if let Some(bp_id) = res.get("breakpointId").and_then(Value::as_str) {
                    let mut s = session.lock().await;
                    s.breakpoint_ids_by_file
                        .entry(rel)
                        .or_default()
                        .push(bp_id.to_string());
                }
            }
        }

        let should_resume_pending = {
            let mut s = session.lock().await;
            s.ready_for_auto_resume = true;
            if s.pending_entry_pause {
                s.pending_entry_pause = false;
                let hit_user_bp = s
                    .call_frames
                    .first()
                    .is_some_and(|top| s.is_initial_bp_match(top));
                if hit_user_bp {
                    s.push_event("stopped", "breakpoint", Some(1), None);
                    false
                } else {
                    true
                }
            } else {
                false
            }
        };

        Self::send_cdp(&session, "Runtime.runIfWaitingForDebugger", json!({})).await?;
        if should_resume_pending {
            let _ = Self::send_cdp(&session, "Debugger.resume", json!({})).await;
        }

        self.sessions.lock().await.insert(
            session_id.clone(),
            OwnedSession {
                inner: session,
                _lifetime: lifetime,
            },
        );
        Ok(json!({ "sessionId": session_id }))
    }

    pub async fn action(&self, payload: Value) -> Result<Value, RpcError> {
        let session_id = payload
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new("Missing debug sessionId."))?;
        let action = payload
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new("Missing debug action."))?;
        let session = self.owned(session_id).await?;

        match action {
            "continue" => {
                Self::send_cdp(&session, "Debugger.resume", json!({})).await?;
                Ok(json!({}))
            }
            "pause" => {
                Self::send_cdp(&session, "Debugger.pause", json!({})).await?;
                Ok(json!({}))
            }
            "next" => {
                Self::send_cdp(&session, "Debugger.stepOver", json!({})).await?;
                Ok(json!({}))
            }
            "stepIn" => {
                Self::send_cdp(&session, "Debugger.stepInto", json!({})).await?;
                Ok(json!({}))
            }
            "stepOut" => {
                Self::send_cdp(&session, "Debugger.stepOut", json!({})).await?;
                Ok(json!({}))
            }
            "threads" => Ok(json!({
                "threads": [{ "id": 1, "name": "Main Thread" }]
            })),
            "stackTrace" => {
                let s = session.lock().await;
                let frames: Vec<Value> = s
                    .call_frames
                    .iter()
                    .enumerate()
                    .map(|(idx, cf)| {
                        let url = s.scripts.get(&cf.script_id).cloned().unwrap_or_default();
                        let (rel, source_name) = s.url_to_relative_and_name(&url);
                        let mut obj = json!({
                            "id": idx as u64,
                            "name": cf.function_name,
                            "line": cf.line_zero_based + 1,
                            "column": cf.col_zero_based + 1,
                            "sourceName": source_name,
                        });
                        if let Some(r) = rel {
                            obj["relativePath"] = json!(r);
                        }
                        obj
                    })
                    .collect();
                Ok(json!({ "frames": frames }))
            }
            "scopes" => {
                let frame_id = payload.get("frameId").and_then(Value::as_u64).unwrap_or(0) as usize;
                let mut s = session.lock().await;
                let scope_chain = s
                    .call_frames
                    .get(frame_id)
                    .map(|f| f.scope_chain.clone())
                    .unwrap_or_default();
                let mut scopes = Vec::new();
                for (name, oid) in scope_chain {
                    let vref = s.next_var_ref;
                    s.next_var_ref += 1;
                    s.var_refs.insert(vref, oid);
                    scopes.push(json!({
                        "name": name,
                        "variablesReference": vref,
                        "expensive": false,
                    }));
                }
                Ok(json!({ "scopes": scopes }))
            }
            "variables" => {
                let vref = payload
                    .get("variablesReference")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let object_id = { session.lock().await.var_refs.get(&vref).cloned() };
                let Some(oid) = object_id else {
                    return Ok(json!({ "variables": [] }));
                };
                let res = Self::send_cdp(
                    &session,
                    "Runtime.getProperties",
                    json!({ "objectId": oid, "ownProperties": true }),
                )
                .await?;
                let mut s = session.lock().await;
                let vars: Vec<Value> = res
                    .get("result")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|prop| {
                                let name = prop.get("name")?.as_str()?;
                                let val_obj = prop.get("value")?;
                                let value = format_remote_object(val_obj);
                                let kind = val_obj.get("type").and_then(Value::as_str);
                                let nested_ref = if let Some(child_oid) =
                                    val_obj.get("objectId").and_then(Value::as_str)
                                {
                                    let r = s.next_var_ref;
                                    s.next_var_ref += 1;
                                    s.var_refs.insert(r, child_oid.to_string());
                                    r
                                } else {
                                    0
                                };
                                let mut obj = json!({
                                    "name": name,
                                    "value": value,
                                    "variablesReference": nested_ref,
                                    "evaluateName": name,
                                });
                                if let Some(t) = kind {
                                    obj["type"] = json!(t);
                                }
                                Some(obj)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(json!({ "variables": vars }))
            }
            "evaluate" => {
                let expr = payload
                    .get("expression")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let frame_id = payload.get("frameId").and_then(Value::as_u64).unwrap_or(0) as usize;
                let call_frame_id = {
                    session
                        .lock()
                        .await
                        .call_frames
                        .get(frame_id)
                        .map(|f| f.call_frame_id.clone())
                };
                let res = if let Some(cfid) = call_frame_id {
                    Self::send_cdp(
                        &session,
                        "Debugger.evaluateOnCallFrame",
                        json!({ "callFrameId": cfid, "expression": expr, "returnByValue": false }),
                    )
                    .await?
                } else {
                    Self::send_cdp(
                        &session,
                        "Runtime.evaluate",
                        json!({ "expression": expr, "returnByValue": false }),
                    )
                    .await?
                };
                let result_obj = res.get("result").cloned().unwrap_or_else(|| json!({}));
                let value = format_remote_object(&result_obj);
                let kind = result_obj.get("type").and_then(Value::as_str);
                let vref = if let Some(oid) = result_obj.get("objectId").and_then(Value::as_str) {
                    let mut s = session.lock().await;
                    let r = s.next_var_ref;
                    s.next_var_ref += 1;
                    s.var_refs.insert(r, oid.to_string());
                    r
                } else {
                    0
                };
                let mut eval = json!({
                    "name": expr,
                    "value": value,
                    "variablesReference": vref,
                    "evaluateName": expr,
                });
                if let Some(t) = kind {
                    eval["type"] = json!(t);
                }
                Ok(json!({ "evaluation": eval }))
            }
            "setBreakpoints" => {
                let rel = payload
                    .get("relativePath")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let old_ids = {
                    session
                        .lock()
                        .await
                        .breakpoint_ids_by_file
                        .remove(&rel)
                        .unwrap_or_default()
                };
                for bid in old_ids {
                    let _ = Self::send_cdp(
                        &session,
                        "Debugger.removeBreakpoint",
                        json!({ "breakpointId": bid }),
                    )
                    .await;
                }
                let file_url = { session.lock().await.file_url_for_rel(&rel) };
                let mut out_bps = Vec::new();
                let mut new_ids = Vec::new();
                if let Some(arr) = payload.get("breakpoints").and_then(Value::as_array) {
                    for bp in arr {
                        let line = bp.get("line").and_then(Value::as_u64).unwrap_or(1);
                        let mut params = json!({
                            "lineNumber": line.saturating_sub(1),
                            "url": file_url,
                        });
                        if let Some(cond) = bp.get("condition").and_then(Value::as_str) {
                            if !cond.is_empty() {
                                params["condition"] = json!(cond);
                            }
                        }
                        match Self::send_cdp(&session, "Debugger.setBreakpointByUrl", params).await
                        {
                            Ok(res) => {
                                if let Some(bid) = res.get("breakpointId").and_then(Value::as_str) {
                                    new_ids.push(bid.to_string());
                                }
                                out_bps
                                    .push(json!({ "verified": true, "line": line, "message": "" }));
                            }
                            Err(e) => {
                                out_bps.push(json!({ "verified": false, "line": line, "message": e.message }));
                            }
                        }
                    }
                }
                if !new_ids.is_empty() {
                    session
                        .lock()
                        .await
                        .breakpoint_ids_by_file
                        .insert(rel, new_ids);
                }
                Ok(json!({ "breakpoints": out_bps }))
            }
            "disconnect" => {
                let mut s = session.lock().await;
                if let Some(mut ch) = s.child.take() {
                    let _ = ch.kill().await;
                }
                if !s.terminated {
                    s.terminated = true;
                    s.push_event("terminated", "Debugger disconnected", None, Some(0));
                }
                Ok(json!({}))
            }
            other => Err(RpcError::new(format!("Unsupported debug action: {other}"))),
        }
    }

    pub async fn poll(&self, payload: Value) -> Result<Value, RpcError> {
        let session_id = payload
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new("Missing debug sessionId."))?;
        let after = payload.get("after").and_then(Value::as_u64).unwrap_or(0);
        let session = self.owned(session_id).await?;
        let s = session.lock().await;
        let events: Vec<Value> = s
            .events
            .iter()
            .filter(|e| e.get("id").and_then(Value::as_u64).unwrap_or(0) > after)
            .cloned()
            .collect();
        Ok(json!({
            "sessionId": session_id,
            "sequence": s.sequence,
            "terminated": s.terminated,
            "connections": [{
                "id": CONNECTION_ID,
                "name": s.program_name,
                "ready": true,
            }],
            "events": events,
        }))
    }
}

fn format_remote_object(obj: &Value) -> String {
    if let Some(val) = obj.get("value") {
        if let Some(s) = val.as_str() {
            return s.to_string();
        }
        return val.to_string();
    }
    if let Some(desc) = obj.get("description").and_then(Value::as_str) {
        return desc.to_string();
    }
    if let Some(unser) = obj.get("unserializableValue").and_then(Value::as_str) {
        return unser.to_string();
    }
    obj.get("type")
        .and_then(Value::as_str)
        .unwrap_or("undefined")
        .to_string()
}
