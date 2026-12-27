//! In-memory, per-`ClientScope` GitLab CLI login session runtime (`gitLabAuth.*` RPCs)
//! plus a loopback dynamic shim (`git`, `gitlab-login`, `glab`) so running terminals,
//! git operations, and AI providers pick up refreshed GitLab tokens live without ever
//! writing tokens to disk or leaking them into UI prompt logs.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    extract::{Query, State as AxumState},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use chrono::{DateTime, Local, NaiveTime, TimeZone, Utc};
use rand::RngCore;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::sync::{broadcast, oneshot, Mutex as AsyncMutex};
use tokio::task::JoinHandle;

use crate::rpc::projects_and_git::no_window_cmd;

pub const SAINT_GITLAB_SHIM_URL_ENV: &str = "SAINT_GITLAB_SHIM_URL";
pub const SAINT_GITLAB_SHIM_TOKEN_ENV: &str = "SAINT_GITLAB_SHIM_TOKEN";
pub const SAINT_GITLAB_SHIM_SCOPE_ENV: &str = "SAINT_GITLAB_SHIM_SCOPE";
pub const SAINT_GITLAB_SHIM_BIN_DIR_ENV: &str = "SAINT_GITLAB_SHIM_BIN_DIR";

pub const SAINT_GITLAB_SHIM_ENV_KEYS: [&str; 4] = [
    SAINT_GITLAB_SHIM_URL_ENV,
    SAINT_GITLAB_SHIM_TOKEN_ENV,
    SAINT_GITLAB_SHIM_SCOPE_ENV,
    SAINT_GITLAB_SHIM_BIN_DIR_ENV,
];

const DEFAULT_SESSION_TTL_SECS: i64 = 2 * 60 * 60;
const DISCONNECT_LOGOUT_GRACE: Duration = Duration::from_secs(60);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(15);
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RAW_OUTPUT_CHARS: usize = 4096;

const IGNORED_SHELL_ENV_KEYS: &[&str] = &[
    "_",
    "_before",
    "_out",
    "_rc",
    "SHLVL",
    "PWD",
    "OLDPWD",
    "RANDOM",
    "LINENO",
    "SECONDS",
    "OPTIND",
    "SAINT_GITLAB_LOGIN_BIN",
    "SAINT_GITLAB_NONCE",
];

fn scope_key(scope: Option<&str>) -> String {
    match scope.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s.to_string(),
        None => "__local__".to_string(),
    }
}

#[derive(Debug, Clone)]
pub struct PendingLoginSnapshot {
    pub verification_url: Option<String>,
    pub user_code: Option<String>,
    pub raw_output: String,
    pub started_at: String,
}

struct PendingLoginHandle {
    snapshot: PendingLoginSnapshot,
    cancel_tx: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct ScopeSessionState {
    env_delta: HashMap<String, String>,
    known_keys: HashSet<String>,
    env_version: u64,
    expired: bool,
    expires_at: Option<String>,
    gitlab_url: Option<String>,
    status_text: Option<String>,
    last_error: Option<String>,
    pending: Option<PendingLoginHandle>,
    expiry_task: Option<JoinHandle<()>>,
    disconnect_task: Option<JoinHandle<()>>,
    active_connections: usize,
}

#[derive(Clone)]
struct ShimMeta {
    url: String,
    token: String,
    bin_dir: PathBuf,
}

struct ShimRuntime {
    meta: ShimMeta,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

#[derive(Clone)]
struct ShimPayload {
    env: HashMap<String, String>,
    unset_keys: Vec<String>,
    version: u64,
}

struct GitLabAuthInner {
    command: String,
    scopes: Mutex<HashMap<String, ScopeSessionState>>,
    shim_meta: Mutex<Option<ShimMeta>>,
    shim_runtime: AsyncMutex<Option<ShimRuntime>>,
    events_tx: broadcast::Sender<(String, Value)>,
}

pub struct GitLabAuthRuntime {
    inner: Arc<GitLabAuthInner>,
}

impl Default for GitLabAuthRuntime {
    fn default() -> Self {
        let command = std::env::var("SAINT_GITLAB_LOGIN_BIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "gitlab-login".to_string());
        Self::with_command(command)
    }
}

impl GitLabAuthRuntime {
    pub fn with_command(command: String) -> Self {
        let (events_tx, _) = broadcast::channel(64);
        Self {
            inner: Arc::new(GitLabAuthInner {
                command,
                scopes: Mutex::new(HashMap::new()),
                shim_meta: Mutex::new(None),
                shim_runtime: AsyncMutex::new(None),
                events_tx,
            }),
        }
    }

    pub fn is_available(&self) -> bool {
        find_executable(&self.inner.command).is_some()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<(String, Value)> {
        self.inner.events_tx.subscribe()
    }

    pub fn scope_key_for(scope: Option<&str>) -> String {
        scope_key(scope)
    }

    pub async fn status(&self, scope: Option<&str>) -> Value {
        let available = self.is_available();
        if available {
            let _ = self.ensure_shim_ready().await;
        }
        let key = scope_key(scope);
        let mut scopes = self.inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
        let state = scopes.entry(key).or_default();
        expire_if_past(state);
        build_status(available, state)
    }

    pub async fn start_login(
        &self,
        scope: Option<&str>,
        raw_gitlab_url: Option<&str>,
        external_events: Option<&broadcast::Sender<Value>>,
    ) -> Value {
        let available = self.is_available();
        let key = scope_key(scope);

        if !available {
            let mut scopes = self.inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
            let state = scopes.entry(key.clone()).or_default();
            state.last_error = Some(format!(
                "Command \"{}\" is not installed on this host.",
                self.inner.command
            ));
            return self.emit_status_locked(&key, false, state, external_events);
        }

        let _ = self.ensure_shim_ready().await;

        let trimmed_url = raw_gitlab_url.map(str::trim).unwrap_or("");
        let normalized_url = if !trimmed_url.is_empty() {
            match normalize_gitlab_url(trimmed_url) {
                Some(pair) => Some(pair),
                None => {
                    let mut scopes = self.inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
                    let state = scopes.entry(key.clone()).or_default();
                    state.last_error = Some(
                        "Invalid GitLab URL. Enter an http:// or https:// URL (e.g. https://gitlab.example.com)."
                            .to_string(),
                    );
                    return self.emit_status_locked(&key, true, state, external_events);
                }
            }
        } else {
            None
        };

        let started_at = now_iso();
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        let (existing_env, initial_status) = {
            let mut scopes = self.inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
            let state = scopes.entry(key.clone()).or_default();
            if state.pending.is_some() {
                return build_status(true, state);
            }
            if let Some((ref origin, _)) = normalized_url {
                state.gitlab_url = Some(origin.clone());
            }
            state.last_error = None;
            state.pending = Some(PendingLoginHandle {
                snapshot: PendingLoginSnapshot {
                    verification_url: None,
                    user_code: None,
                    raw_output: String::new(),
                    started_at: started_at.clone(),
                },
                cancel_tx: Some(cancel_tx),
            });
            let env_copy = state.env_delta.clone();
            let status = self.emit_status_locked(&key, true, state, external_events);
            (env_copy, status)
        };

        let inner = self.inner.clone();
        let ext_events = external_events.cloned();
        let resolved_bin = find_executable(&inner.command)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| inner.command.clone());

        tokio::spawn(async move {
            let nonce = random_hex(12);
            let mut cmd = no_window_cmd("sh");
            cmd.arg("-c")
                .arg(login_wrapper_script())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .env_remove("CLAUDECODE")
                .env("SAINT_GITLAB_LOGIN_BIN", &resolved_bin)
                .env("SAINT_GITLAB_NONCE", &nonce);
            for (k, v) in &existing_env {
                cmd.env(k, v);
            }
            if let Some((ref origin, ref host)) = normalized_url {
                cmd.env("GITLAB_URL", origin);
                cmd.env("GITLAB_HOST", host);
            }

            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(err) => {
                    let mut scopes = inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(state) = scopes.get_mut(&key) {
                        state.pending = None;
                        state.last_error =
                            Some(format!("Failed to start {}: {err}", inner.command));
                        emit_status_inner(&inner, &key, true, state, ext_events.as_ref());
                    }
                    return;
                }
            };

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            let stdout_task = tokio::spawn(async move {
                let mut buf = Vec::new();
                if let Some(mut out) = stdout {
                    let _ = out.read_to_end(&mut buf).await;
                }
                String::from_utf8_lossy(&buf).to_string()
            });

            let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel::<String>(64);
            if let Some(mut err_stream) = stderr {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let mut pending_bytes = Vec::<u8>::new();
                    loop {
                        match err_stream.read(&mut buf).await {
                            Ok(0) => {
                                if !pending_bytes.is_empty() {
                                    let text = String::from_utf8_lossy(&pending_bytes).to_string();
                                    let _ = chunk_tx.send(text).await;
                                }
                                break;
                            }
                            Ok(n) => {
                                pending_bytes.extend_from_slice(&buf[..n]);
                                let valid_up_to = match std::str::from_utf8(&pending_bytes) {
                                    Ok(_) => pending_bytes.len(),
                                    Err(err) => err.valid_up_to(),
                                };
                                if valid_up_to > 0 {
                                    let text =
                                        String::from_utf8_lossy(&pending_bytes[..valid_up_to])
                                            .to_string();
                                    pending_bytes.drain(..valid_up_to);
                                    if chunk_tx.send(text).await.is_err() {
                                        break;
                                    }
                                } else if pending_bytes.len() > 8 {
                                    let text = String::from_utf8_lossy(&pending_bytes).to_string();
                                    pending_bytes.clear();
                                    if chunk_tx.send(text).await.is_err() {
                                        break;
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }
                });
            } else {
                drop(chunk_tx);
            }

            let timeout = tokio::time::sleep(LOGIN_TIMEOUT);
            tokio::pin!(timeout);

            loop {
                tokio::select! {
                    _ = &mut cancel_rx => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        return;
                    }
                    _ = &mut timeout => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        let mut scopes = inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(state) = scopes.get_mut(&key) {
                            if state.pending.as_ref().is_some_and(|p| p.snapshot.started_at == started_at) {
                                state.pending = None;
                                state.last_error = Some("Timed out waiting for GitLab authorization.".to_string());
                                emit_status_inner(&inner, &key, true, state, ext_events.as_ref());
                            }
                        }
                        return;
                    }
                    maybe_chunk = chunk_rx.recv() => {
                        match maybe_chunk {
                            Some(chunk) => {
                                if chunk.is_empty() {
                                    continue;
                                }
                                let mut scopes = inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some(state) = scopes.get_mut(&key) {
                                    let mut should_emit = false;
                                    let mut inferred_url: Option<String> = None;
                                    if let Some(ref mut pending) = state.pending {
                                        if pending.snapshot.started_at == started_at {
                                            let prev_len = pending.snapshot.raw_output.len();
                                            append_capped(&mut pending.snapshot.raw_output, &chunk);
                                            let (url, code) = parse_gitlab_device_prompt(&pending.snapshot.raw_output);
                                            let next_url = url.or_else(|| pending.snapshot.verification_url.clone());
                                            let next_code = code.or_else(|| pending.snapshot.user_code.clone());
                                            let changed = next_url != pending.snapshot.verification_url
                                                || next_code != pending.snapshot.user_code;
                                            pending.snapshot.verification_url = next_url.clone();
                                            pending.snapshot.user_code = next_code;
                                            if state.gitlab_url.is_none() {
                                                if let Some(ref vurl) = next_url {
                                                    if let Some((origin, _)) = normalize_gitlab_url(vurl) {
                                                        inferred_url = Some(origin);
                                                    }
                                                }
                                            }
                                            should_emit = changed || prev_len == 0;
                                        }
                                    }
                                    if let Some(origin) = inferred_url {
                                        state.gitlab_url = Some(origin);
                                    }
                                    if should_emit {
                                        emit_status_inner(&inner, &key, true, state, ext_events.as_ref());
                                    }
                                }
                            }
                            None => break,
                        }
                    }
                }
            }

            let exit = tokio::select! {
                _ = &mut cancel_rx => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return;
                }
                _ = &mut timeout => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    let mut scopes = inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(state) = scopes.get_mut(&key) {
                        if state.pending.as_ref().is_some_and(|p| p.snapshot.started_at == started_at) {
                            state.pending = None;
                            state.last_error = Some("Timed out waiting for GitLab authorization.".to_string());
                            emit_status_inner(&inner, &key, true, state, ext_events.as_ref());
                        }
                    }
                    return;
                }
                res = child.wait() => res,
            };
            let stdout_capture = tokio::select! {
                _ = &mut cancel_rx => return,
                _ = &mut timeout => return,
                res = stdout_task => res.unwrap_or_default(),
            };

            let raw_prompt = {
                let mut scopes = inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
                let Some(state) = scopes.get_mut(&key) else {
                    return;
                };
                let matched = state
                    .pending
                    .as_ref()
                    .filter(|p| p.snapshot.started_at == started_at)
                    .map(|p| p.snapshot.raw_output.clone());
                let Some(raw) = matched else {
                    return;
                };
                state.pending = None;
                raw
            };

            let captured_delta = parse_captured_env_delta(&stdout_capture, &nonce);

            match (exit, captured_delta) {
                (Ok(status), Some(delta)) if status.success() && !delta.is_empty() => {
                    // Commit `env_delta` immediately BEFORE awaiting `query_status_text` so
                    // concurrent `status()` calls never observe a transient unauthenticated gap.
                    {
                        let mut scopes = inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
                        let state = scopes.entry(key.clone()).or_default();
                        for k in delta.keys() {
                            state.known_keys.insert(k.clone());
                        }
                        if state.gitlab_url.is_none() {
                            if let Some((origin, _)) = delta
                                .get("GITLAB_URL")
                                .or_else(|| delta.get("GITLAB_HOST"))
                                .and_then(|u| normalize_gitlab_url(u))
                            {
                                state.gitlab_url = Some(origin);
                            }
                        }
                        state.env_delta = delta.clone();
                        state.env_version += 1;
                        state.expired = false;
                        state.last_error = None;
                    }
                    let status_output = query_status_text(&resolved_bin, &delta).await;
                    let combined_text = status_output.as_deref().unwrap_or(&raw_prompt);
                    let expires_at = delta
                        .get("GITLAB_LOGIN_EXPIRES")
                        .and_then(|s| s.trim().parse::<i64>().ok())
                        .filter(|&epoch| epoch > 1_000_000_000)
                        .and_then(|epoch| DateTime::<Utc>::from_timestamp(epoch, 0))
                        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
                        .unwrap_or_else(|| parse_gitlab_expiry_iso(combined_text, Utc::now()));

                    let delay = DateTime::parse_from_rfc3339(&expires_at)
                        .ok()
                        .map(|dt| {
                            let secs = (dt.with_timezone(&Utc) - Utc::now()).num_milliseconds();
                            Duration::from_millis(secs.max(1_000) as u64)
                        })
                        .unwrap_or_else(|| Duration::from_secs(DEFAULT_SESSION_TTL_SECS as u64));

                    let inner_exp = inner.clone();
                    let key_exp = key.clone();
                    let ext_exp = ext_events.clone();
                    let expiry_handle = tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        mark_expired_inner(
                            &inner_exp,
                            &key_exp,
                            "GitLab session has expired.",
                            ext_exp.as_ref(),
                        );
                    });

                    let mut scopes = inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
                    let state = scopes.entry(key.clone()).or_default();
                    if let Some(prev) = state.expiry_task.take() {
                        prev.abort();
                    }
                    for k in delta.keys() {
                        state.known_keys.insert(k.clone());
                    }
                    let inferred_host = state
                        .gitlab_url
                        .as_deref()
                        .and_then(normalize_gitlab_url)
                        .map(|(_, h)| h)
                        .or_else(|| {
                            delta
                                .get("GITLAB_URL")
                                .or_else(|| delta.get("GITLAB_HOST"))
                                .and_then(|u| normalize_gitlab_url(u))
                                .map(|(_, h)| h)
                        });
                    if state.gitlab_url.is_none() {
                        if let Some((origin, _)) = delta
                            .get("GITLAB_URL")
                            .or_else(|| delta.get("GITLAB_HOST"))
                            .and_then(|u| normalize_gitlab_url(u))
                        {
                            state.gitlab_url = Some(origin);
                        }
                    }
                    state.env_delta = delta;
                    state.env_version += 1;
                    state.expired = false;
                    state.last_error = None;
                    state.expires_at = Some(expires_at);
                    state.status_text = Some(match inferred_host {
                        Some(host) => format!("{host} · in-memory token only"),
                        None => "In-memory token only".to_string(),
                    });
                    state.expiry_task = Some(expiry_handle);
                    emit_status_inner(&inner, &key, true, state, ext_events.as_ref());
                }
                (Ok(status), _) => {
                    let detail = raw_prompt.trim();
                    let msg = if !detail.is_empty() {
                        detail.to_string()
                    } else if status.success() {
                        "gitlab-login completed without exporting any GitLab credentials."
                            .to_string()
                    } else {
                        format!(
                            "gitlab-login exited with code {}.",
                            status.code().unwrap_or(-1)
                        )
                    };
                    let mut scopes = inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(state) = scopes.get_mut(&key) {
                        state.last_error = Some(msg);
                        emit_status_inner(&inner, &key, true, state, ext_events.as_ref());
                    }
                }
                (Err(err), _) => {
                    let mut scopes = inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(state) = scopes.get_mut(&key) {
                        state.last_error = Some(format!("GitLab login process error: {err}"));
                        emit_status_inner(&inner, &key, true, state, ext_events.as_ref());
                    }
                }
            }
        });

        initial_status
    }

    pub async fn cancel_login(
        &self,
        scope: Option<&str>,
        external_events: Option<&broadcast::Sender<Value>>,
    ) -> Value {
        let available = self.is_available();
        let key = scope_key(scope);
        let mut scopes = self.inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
        let state = scopes.entry(key.clone()).or_default();
        if let Some(mut pending) = state.pending.take() {
            if let Some(tx) = pending.cancel_tx.take() {
                let _ = tx.send(());
            }
        }
        self.emit_status_locked(&key, available, state, external_events)
    }

    pub async fn logout(
        &self,
        scope: Option<&str>,
        external_events: Option<&broadcast::Sender<Value>>,
    ) -> Value {
        let available = self.is_available();
        let key = scope_key(scope);
        let existing_env = {
            let mut scopes = self.inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
            let state = scopes.entry(key.clone()).or_default();
            if let Some(mut pending) = state.pending.take() {
                if let Some(tx) = pending.cancel_tx.take() {
                    let _ = tx.send(());
                }
            }
            if let Some(t) = state.expiry_task.take() {
                t.abort();
            }
            if let Some(t) = state.disconnect_task.take() {
                t.abort();
            }
            let prev = std::mem::take(&mut state.env_delta);
            if !prev.is_empty() {
                state.env_version += 1;
            }
            state.expired = false;
            state.expires_at = None;
            state.status_text = None;
            prev
        };

        if available && !existing_env.is_empty() {
            let resolved_bin = find_executable(&self.inner.command)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| self.inner.command.clone());
            run_remote_logout(&resolved_bin, &existing_env).await;
        }

        let mut scopes = self.inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
        let state = scopes.entry(key.clone()).or_default();
        self.emit_status_locked(&key, available, state, external_events)
    }

    pub fn note_client_connected(&self, scope: Option<&str>) {
        let key = scope_key(scope);
        let mut scopes = self.inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
        let state = scopes.entry(key).or_default();
        state.active_connections += 1;
        if let Some(handle) = state.disconnect_task.take() {
            handle.abort();
        }
    }

    pub fn note_client_disconnected(&self, scope: Option<&str>) {
        let key = scope_key(scope);
        let mut scopes = self.inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = scopes.get_mut(&key) else {
            return;
        };
        state.active_connections = state.active_connections.saturating_sub(1);
        if state.active_connections == 0 && !state.env_delta.is_empty() {
            if let Some(prev) = state.disconnect_task.take() {
                prev.abort();
            }
            let inner = self.inner.clone();
            let key_clone = key.clone();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                state.disconnect_task = Some(rt.spawn(async move {
                    tokio::time::sleep(DISCONNECT_LOGOUT_GRACE).await;
                    let still_disconnected_env = {
                        let mut scopes = inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
                        let Some(st) = scopes.get_mut(&key_clone) else {
                            return;
                        };
                        if st.active_connections > 0 {
                            return;
                        }
                        if let Some(t) = st.expiry_task.take() {
                            t.abort();
                        }
                        let prev = std::mem::take(&mut st.env_delta);
                        if !prev.is_empty() {
                            st.env_version += 1;
                        }
                        st.expired = false;
                        st.expires_at = None;
                        st.status_text = None;
                        st.last_error = None;
                        emit_status_inner(
                            &inner,
                            &key_clone,
                            find_executable(&inner.command).is_some(),
                            st,
                            None,
                        );
                        prev
                    };
                    if !still_disconnected_env.is_empty() {
                        let resolved_bin = find_executable(&inner.command)
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|| inner.command.clone());
                        run_remote_logout(&resolved_bin, &still_disconnected_env).await;
                    }
                }));
            }
        }
    }

    pub async fn dispose_all(&self) {
        let keys: Vec<String> = {
            let scopes = self.inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
            scopes.keys().cloned().collect()
        };
        for key in keys {
            let scope = if key == "__local__" {
                None
            } else {
                Some(key.as_str())
            };
            let _ = self.logout(scope, None).await;
        }
        let mut shim_guard = self.inner.shim_runtime.lock().await;
        if let Some(mut runtime) = shim_guard.take() {
            if let Some(tx) = runtime.shutdown_tx.take() {
                let _ = tx.send(());
            }
            let _ = std::fs::remove_dir_all(&runtime.meta.bin_dir);
        }
        if let Ok(mut meta) = self.inner.shim_meta.lock() {
            *meta = None;
        }
    }

    /// Returns the active GitLab in-memory env delta for `scope`, or the sole active scope when
    /// `scope` is `None`.
    pub fn active_env_for_scope(&self, scope: Option<&str>) -> HashMap<String, String> {
        let mut scopes = self.inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(raw) = scope.map(str::trim).filter(|s| !s.is_empty()) {
            let key = scope_key(Some(raw));
            if let Some(state) = scopes.get_mut(&key) {
                if expire_if_past(state) {
                    emit_status_inner(&self.inner, &key, true, state, None);
                }
                return state.env_delta.clone();
            }
            return HashMap::new();
        }
        resolve_sole_active_env_locked(&self.inner, &mut scopes)
            .map(|(_, env, _, _)| env)
            .unwrap_or_default()
    }

    /// Returns the loopback dynamic shim env vars (`PATH` with shim dir prepended +
    /// `SAINT_GITLAB_SHIM_*`) if the shim is already initialized.
    pub fn shim_env_for_scope(
        &self,
        scope: Option<&str>,
        existing_path: Option<&str>,
    ) -> HashMap<String, String> {
        let meta = self.inner.shim_meta.lock().ok().and_then(|g| g.clone());
        let cur_path = existing_path
            .map(str::to_string)
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default();
        let Some(meta) = meta else {
            let clean = shim_path(None, &cur_path);
            return if clean == cur_path {
                HashMap::new()
            } else {
                HashMap::from([("PATH".to_string(), clean)])
            };
        };
        let bin_str = meta.bin_dir.to_string_lossy().into_owned();
        let next_path = shim_path(Some(&bin_str), &cur_path);
        let mut out = HashMap::new();
        out.insert("PATH".to_string(), next_path);
        out.insert(SAINT_GITLAB_SHIM_URL_ENV.to_string(), meta.url);
        out.insert(SAINT_GITLAB_SHIM_TOKEN_ENV.to_string(), meta.token);
        out.insert(
            SAINT_GITLAB_SHIM_SCOPE_ENV.to_string(),
            scope.unwrap_or("").to_string(),
        );
        out.insert(SAINT_GITLAB_SHIM_BIN_DIR_ENV.to_string(), bin_str);
        out
    }

    /// Ensures the dynamic shim is running (when `gitlab-login` is installed) and returns
    /// the combined active GitLab env delta + dynamic shim env for child processes (git,
    /// terminals, AI providers).
    pub async fn child_env_for_scope(&self, scope: Option<&str>) -> HashMap<String, String> {
        if self.is_available() {
            let _ = self.ensure_shim_ready().await;
        }
        let mut out = self.active_env_for_scope(scope);
        for (k, v) in self.shim_env_for_scope(scope, None) {
            out.insert(k, v);
        }
        out
    }

    /// Inspects git/CLI error output and marks the active GitLab session expired when the
    /// remote indicates session expiry / auth failure.
    pub fn mark_expired_if_needed(&self, scope: Option<&str>, stderr: &str) {
        if !is_gitlab_session_expired_error(stderr) {
            return;
        }
        let key = if let Some(s) = scope.map(str::trim).filter(|s| !s.is_empty()) {
            scope_key(Some(s))
        } else {
            let mut scopes = self.inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
            match resolve_sole_active_env_locked(&self.inner, &mut scopes) {
                Some((sole_key, _, _, _)) => sole_key,
                None => return,
            }
        };
        mark_expired_inner(&self.inner, &key, "GitLab session has expired.", None);
    }

    /// Starts the loopback HTTP shim server and writes `0700` `git`, `gitlab-login`, and
    /// `glab` POSIX wrappers when `gitlab-login` is installed on Unix hosts.
    pub async fn ensure_shim_ready(&self) -> Option<()> {
        if cfg!(windows) {
            return None;
        }
        if !self.is_available() {
            return None;
        }
        let mut guard = self.inner.shim_runtime.lock().await;
        if guard.is_some() {
            return Some(());
        }

        let token = random_hex(32);
        let bin_dir = std::env::temp_dir().join(format!(
            "saint-gitlab-git-shim-{}-{}",
            std::process::id(),
            random_hex(4)
        ));
        if std::fs::create_dir_all(&bin_dir).is_err() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&bin_dir, std::fs::Permissions::from_mode(0o700));
        }

        let bin_dir_canon = std::fs::canonicalize(&bin_dir).unwrap_or(bin_dir);
        for cmd_name in ["git", "gitlab-login", "glab"] {
            let wrapper_path = bin_dir_canon.join(cmd_name);
            let script = build_posix_shim_wrapper(&bin_dir_canon, cmd_name);
            if std::fs::write(&wrapper_path, script).is_err() {
                let _ = std::fs::remove_dir_all(&bin_dir_canon);
                return None;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&wrapper_path, std::fs::Permissions::from_mode(0o700));
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.ok()?;
        let port = listener.local_addr().ok()?.port();
        let url = format!("http://127.0.0.1:{port}/env");

        let shim_state = ShimServerState {
            inner: self.inner.clone(),
            expected_bearer: format!("Bearer {token}"),
        };
        let app = Router::new()
            .route("/env", get(handle_shim_env))
            .route("/shell-env", get(handle_shim_shell_env))
            .with_state(shim_state);

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        let meta = ShimMeta {
            url,
            token,
            bin_dir: bin_dir_canon,
        };
        if let Ok(mut meta_guard) = self.inner.shim_meta.lock() {
            *meta_guard = Some(meta.clone());
        }
        *guard = Some(ShimRuntime {
            meta,
            shutdown_tx: Some(shutdown_tx),
        });
        Some(())
    }

    fn emit_status_locked(
        &self,
        key: &str,
        available: bool,
        state: &mut ScopeSessionState,
        external_events: Option<&broadcast::Sender<Value>>,
    ) -> Value {
        emit_status_inner(&self.inner, key, available, state, external_events)
    }
}

#[derive(Clone)]
struct ShimServerState {
    inner: Arc<GitLabAuthInner>,
    expected_bearer: String,
}

#[derive(Deserialize)]
struct ShellEnvQuery {
    since: Option<String>,
}

async fn handle_shim_env(
    AxumState(st): AxumState<ShimServerState>,
    headers: HeaderMap,
) -> Response {
    if !authorize_shim_request(&headers, &st.expected_bearer) {
        return (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"error":"forbidden"}"#,
        )
            .into_response();
    }
    let raw_scope = headers
        .get("x-saint-client-scope")
        .and_then(|v| v.to_str().ok());
    let payload = resolve_shim_payload(&st.inner, raw_scope);
    let body = json!({
        "env": payload.env,
        "unsetKeys": payload.unset_keys,
        "version": payload.version,
    })
    .to_string();
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

async fn handle_shim_shell_env(
    AxumState(st): AxumState<ShimServerState>,
    headers: HeaderMap,
    Query(query): Query<ShellEnvQuery>,
) -> Response {
    if !authorize_shim_request(&headers, &st.expected_bearer) {
        return (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"error":"forbidden"}"#,
        )
            .into_response();
    }
    let raw_scope = headers
        .get("x-saint-client-scope")
        .and_then(|v| v.to_str().ok());
    let payload = resolve_shim_payload(&st.inner, raw_scope);
    if let Some(since_raw) = query.since.as_deref() {
        if let Ok(since_ver) = since_raw.trim().parse::<u64>() {
            if since_ver == payload.version {
                return (
                    StatusCode::NO_CONTENT,
                    [(header::CACHE_CONTROL, "no-store")],
                )
                    .into_response();
            }
        }
    }
    let mut lines = Vec::new();
    for key in &payload.unset_keys {
        if is_valid_shell_ident(key) {
            lines.push(format!("unset {key}"));
        }
    }
    let mut sorted_entries: Vec<(&String, &String)> = payload.env.iter().collect();
    sorted_entries.sort_by(|a, b| a.0.cmp(b.0));
    for (key, value) in sorted_entries {
        if is_valid_shell_ident(key) {
            lines.push(format!("export {key}={}", shell_quote(value)));
        }
    }
    lines.push(format!("_SAINT_GITLAB_ENV_VER={}", payload.version));
    let body = format!("{}\n", lines.join("\n"));
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

fn authorize_shim_request(headers: &HeaderMap, expected_bearer: &str) -> bool {
    let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    constant_time_eq(auth.as_bytes(), expected_bearer.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn resolve_shim_payload(inner: &GitLabAuthInner, raw_scope: Option<&str>) -> ShimPayload {
    let mut scopes = inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(raw) = raw_scope.map(str::trim).filter(|s| !s.is_empty()) {
        let key = if raw == "__local__" {
            "__local__".to_string()
        } else {
            raw.to_string()
        };
        if let Some(state) = scopes.get_mut(&key) {
            if expire_if_past(state) {
                emit_status_inner(inner, &key, true, state, None);
            }
            let unset_keys: Vec<String> = state
                .known_keys
                .iter()
                .filter(|k| !state.env_delta.contains_key(*k))
                .cloned()
                .collect();
            return ShimPayload {
                env: state.env_delta.clone(),
                unset_keys,
                version: state.env_version,
            };
        }
        return ShimPayload {
            env: HashMap::new(),
            unset_keys: Vec::new(),
            version: 0,
        };
    }

    if let Some((_, env, known_keys, version)) = resolve_sole_active_env_locked(inner, &mut scopes)
    {
        let unset_keys: Vec<String> = known_keys
            .into_iter()
            .filter(|k| !env.contains_key(k))
            .collect();
        return ShimPayload {
            env,
            unset_keys,
            version,
        };
    }

    ShimPayload {
        env: HashMap::new(),
        unset_keys: Vec::new(),
        version: 0,
    }
}

type SoleScopeEnv = (String, HashMap<String, String>, Vec<String>, u64);

fn resolve_sole_active_env_locked(
    inner: &GitLabAuthInner,
    scopes: &mut HashMap<String, ScopeSessionState>,
) -> Option<SoleScopeEnv> {
    let mut matched: Option<SoleScopeEnv> = None;
    let keys: Vec<String> = scopes.keys().cloned().collect();
    for key in keys {
        let Some(state) = scopes.get_mut(&key) else {
            continue;
        };
        if expire_if_past(state) {
            emit_status_inner(inner, &key, true, state, None);
        }
        if state.env_delta.is_empty() && state.known_keys.is_empty() {
            continue;
        }
        if matched.is_some() {
            return None;
        }
        matched = Some((
            key,
            state.env_delta.clone(),
            state.known_keys.iter().cloned().collect(),
            state.env_version,
        ));
    }
    matched
}

fn expire_if_past(state: &mut ScopeSessionState) -> bool {
    if state.env_delta.is_empty() {
        return false;
    }
    let Some(exp) = state.expires_at.as_deref() else {
        return false;
    };
    let Ok(ts) = DateTime::parse_from_rfc3339(exp) else {
        return false;
    };
    if ts.with_timezone(&Utc) <= Utc::now() {
        state.env_delta.clear();
        state.env_version += 1;
        state.expires_at = None;
        state.expired = true;
        state.status_text = Some("GitLab session has expired.".to_string());
        if let Some(t) = state.expiry_task.take() {
            t.abort();
        }
        return true;
    }
    false
}

fn mark_expired_inner(
    inner: &GitLabAuthInner,
    key: &str,
    reason: &str,
    external_events: Option<&broadcast::Sender<Value>>,
) {
    let available = find_executable(&inner.command).is_some();
    let mut scopes = inner.scopes.lock().unwrap_or_else(|e| e.into_inner());
    let Some(state) = scopes.get_mut(key) else {
        return;
    };
    let had_session = !state.env_delta.is_empty();
    let changed = had_session || !state.expired || state.status_text.as_deref() != Some(reason);
    state.env_delta.clear();
    if had_session {
        state.env_version += 1;
    }
    state.expires_at = None;
    state.expired = true;
    state.status_text = Some(reason.to_string());
    if let Some(t) = state.expiry_task.take() {
        t.abort();
    }
    if changed {
        emit_status_inner(inner, key, available, state, external_events);
    }
}

fn build_status(available: bool, state: &ScopeSessionState) -> Value {
    let pending_flow = state.pending.as_ref().map(|p| {
        json!({
            "verificationUrl": p.snapshot.verification_url,
            "userCode": p.snapshot.user_code,
            "rawOutput": p.snapshot.raw_output,
            "startedAt": p.snapshot.started_at,
        })
    });
    json!({
        "available": available,
        "authenticated": !state.env_delta.is_empty(),
        "expired": state.expired,
        "expiresAt": state.expires_at,
        "gitlabUrl": state.gitlab_url,
        "statusText": state.status_text,
        "pendingFlow": pending_flow,
        "lastError": state.last_error,
    })
}

fn emit_status_inner(
    inner: &GitLabAuthInner,
    key: &str,
    available: bool,
    state: &mut ScopeSessionState,
    external_events: Option<&broadcast::Sender<Value>>,
) -> Value {
    let status = build_status(available, state);
    let event = json!({ "status": status });
    let _ = inner.events_tx.send((key.to_string(), event.clone()));
    if let Some(ext) = external_events {
        let _ = ext.send(event);
    }
    status
}

/// POSIX sh wrapper that runs `gitlab-login login` without letting stdout secrets reach stderr
/// (`rawOutput`). Snapshots environment before & after `eval "$_out"` on stdout framed with a
/// per-run nonce using python3 -> node -> POSIX awk.
fn login_wrapper_script() -> &'static str {
    r#"
_dump_env() {
  if command -v python3 >/dev/null 2>&1; then
    python3 -c 'import os,json; print(json.dumps(dict(os.environ)))'
  elif command -v node >/dev/null 2>&1; then
    node -e 'process.stdout.write(JSON.stringify(process.env) + "\n")'
  else
    LC_ALL=C awk 'BEGIN { for (k in ENVIRON) { v = ENVIRON[k]; printf "%d:%s=%d:%s\n", length(k), k, length(v), v } }'
  fi
}
printf '__SAINT_ENV_BEFORE_%s__\n' "$SAINT_GITLAB_NONCE"
_dump_env
printf '__SAINT_ENV_MID_%s__\n' "$SAINT_GITLAB_NONCE"
_out="$("$SAINT_GITLAB_LOGIN_BIN" login)"
_rc=$?
if [ "$_rc" -ne 0 ]; then
  if [ -n "$_out" ]; then
    case "$_out" in
      *export\ *) ;;
      *) printf '%s\n' "$_out" >&2 ;;
    esac
  fi
  exit "$_rc"
fi
eval "$_out"
printf '__SAINT_ENV_AFTER_%s__\n' "$SAINT_GITLAB_NONCE"
_dump_env
printf '__SAINT_ENV_END_%s__\n' "$SAINT_GITLAB_NONCE"
"#
}

const LOGOUT_WRAPPER_SCRIPT: &str = r#"
_out="$("$SAINT_GITLAB_LOGIN_BIN" logout)"
_rc=$?
if [ "$_rc" -eq 0 ] && [ -n "$_out" ]; then
  eval "$_out"
fi
exit "$_rc"
"#;

fn is_saint_shim_dir(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("saint-gitlab-git-shim-"))
}

fn shim_path(bin: Option<&str>, inherited: &str) -> String {
    let sep = if cfg!(windows) { ";" } else { ":" };
    let entries = inherited.split(sep).filter(|entry| {
        !inherited.is_empty()
            && !is_saint_shim_dir(Path::new(entry))
            && !bin.is_some_and(|active| Path::new(entry) == Path::new(active))
    });
    bin.into_iter().chain(entries).collect::<Vec<_>>().join(sep)
}

fn build_posix_shim_wrapper(bin_dir: &Path, command_name: &str) -> String {
    let dir_q = shell_quote(&bin_dir.to_string_lossy());
    let cmd_q = shell_quote(command_name);
    format!(
        r#"#!/bin/sh
_shim_dir={dir_q}
_cmd={cmd_q}
# exec preserves the PID, so the same command in the same process is this wrapper calling
# itself. Another command is not: `gitlab-login run git pull` execs git in its own process.
# A real git hook runs in a new process.
if [ "$SAINT_GITLAB_SHIM_EXEC_PID" = "$_cmd:$$" ]; then
  echo "$_cmd: recursive Saint shim" >&2
  exit 126
fi
export SAINT_GITLAB_SHIM_EXEC_PID="$_cmd:$$"
# External wrappers can spawn a child instead of exec. Allow nested git hooks
# but bound the chain even when every invocation gets a fresh PID.
case "${{SAINT_GITLAB_SHIM_DEPTH:-0}}" in
  [0-7]) export SAINT_GITLAB_SHIM_DEPTH=$((${{SAINT_GITLAB_SHIM_DEPTH:-0}} + 1)) ;;
  *) echo "$_cmd: Saint shim recursion limit reached" >&2; exit 126 ;;
esac
if [ -n "$SAINT_GITLAB_SHIM_URL" ] && [ -n "$SAINT_GITLAB_SHIM_TOKEN" ]; then
  _shell_url="${{SAINT_GITLAB_SHIM_URL%/env}}/shell-env"
  _exports=''
  if command -v curl >/dev/null 2>&1; then
    if [ -n "$SAINT_GITLAB_SHIM_SCOPE" ]; then
      _exports="$(curl -fsS --max-time 2 -H "Authorization: Bearer $SAINT_GITLAB_SHIM_TOKEN" -H "X-Saint-Client-Scope: $SAINT_GITLAB_SHIM_SCOPE" "$_shell_url" 2>/dev/null || true)"
    else
      _exports="$(curl -fsS --max-time 2 -H "Authorization: Bearer $SAINT_GITLAB_SHIM_TOKEN" "$_shell_url" 2>/dev/null || true)"
    fi
  elif command -v python3 >/dev/null 2>&1; then
    _exports="$(python3 -c 'import os,urllib.request; h={{"Authorization":"Bearer "+os.environ["SAINT_GITLAB_SHIM_TOKEN"]}}; s=os.environ.get("SAINT_GITLAB_SHIM_SCOPE",""); h.update({{"X-Saint-Client-Scope":s}} if s else {{}}); u=os.environ["SAINT_GITLAB_SHIM_URL"].removesuffix("/env")+"/shell-env"; req=urllib.request.Request(u,headers=h); print(urllib.request.urlopen(req,timeout=2).read().decode(),end="")' 2>/dev/null || true)"
  fi
  if [ -n "$_exports" ]; then
    eval "$_exports"
  fi
fi
_old_ifs="$IFS"
IFS=':'
set -f
_real=''
for _d in $PATH; do
  [ -z "$_d" ] && continue
  case "/$_d/" in
    */saint-gitlab-git-shim-*/*) continue ;;
  esac
  if [ -x "$_d/$_cmd" ] && [ ! -d "$_d/$_cmd" ]; then
    # Skip directory aliases, legacy Node runners and links back to this wrapper.
    [ "$_d" -ef "$_shim_dir" ] && continue
    [ -f "$_d/git-shim.mjs" ] && continue
    [ "$_d/$_cmd" -ef "$0" ] && continue
    _real="$_d/$_cmd"
    break
  fi
done
IFS="$_old_ifs"
if [ -z "$_real" ]; then
  echo "$_cmd: command not found" >&2
  exit 127
fi
exec "$_real" "$@"
"#
    )
}

async fn query_status_text(bin: &str, env_delta: &HashMap<String, String>) -> Option<String> {
    let mut cmd = no_window_cmd(bin);
    cmd.arg("status")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in env_delta {
        cmd.env(k, v);
    }
    let output = tokio::time::timeout(STATUS_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    let trimmed = combined.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

async fn run_remote_logout(bin: &str, env_delta: &HashMap<String, String>) {
    let mut cmd = no_window_cmd("sh");
    cmd.arg("-c")
        .arg(LOGOUT_WRAPPER_SCRIPT)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .env("SAINT_GITLAB_LOGIN_BIN", bin);
    for (k, v) in env_delta {
        cmd.env(k, v);
    }
    let _ = tokio::time::timeout(LOGOUT_TIMEOUT, cmd.status()).await;
}

fn parse_captured_env_delta(stdout: &str, nonce: &str) -> Option<HashMap<String, String>> {
    let before_marker = format!("__SAINT_ENV_BEFORE_{nonce}__\n");
    let mid_marker = format!("__SAINT_ENV_MID_{nonce}__\n");
    let after_marker = format!("__SAINT_ENV_AFTER_{nonce}__\n");
    let end_marker = format!("__SAINT_ENV_END_{nonce}__");

    let b_start = stdout.find(&before_marker)? + before_marker.len();
    let b_end = stdout[b_start..].find(&mid_marker)? + b_start;
    let a_start = stdout[b_end..].find(&after_marker)? + b_end + after_marker.len();
    let a_end = stdout[a_start..].find(&end_marker)? + a_start;

    let before_map = parse_env_dump(&stdout[b_start..b_end])?;
    let after_map = parse_env_dump(&stdout[a_start..a_end])?;

    let mut delta = HashMap::new();
    for (k, v) in after_map {
        if IGNORED_SHELL_ENV_KEYS.contains(&k.as_str()) {
            continue;
        }
        if before_map.get(&k) != Some(&v) {
            delta.insert(k, v);
        }
    }
    Some(delta)
}

fn parse_env_dump(raw: &str) -> Option<HashMap<String, String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(HashMap::new());
    }
    if trimmed.starts_with('{') {
        let obj: serde_json::Map<String, Value> = serde_json::from_str(trimmed).ok()?;
        let mut map = HashMap::with_capacity(obj.len());
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                map.insert(k, s.to_string());
            }
        }
        return Some(map);
    }
    // Length-prefixed awk fallback: `<klen>:<key>=<vlen>:<val>\n`
    let bytes = raw.as_bytes();
    let mut pos = 0;
    let mut map = HashMap::new();
    while pos < bytes.len() {
        while pos < bytes.len() && (bytes[pos] == b'\n' || bytes[pos] == b'\r') {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let colon1 = bytes[pos..].iter().position(|&b| b == b':')? + pos;
        let klen: usize = std::str::from_utf8(&bytes[pos..colon1])
            .ok()?
            .parse()
            .ok()?;
        let k_start = colon1 + 1;
        let k_end = k_start.checked_add(klen)?;
        if k_end >= bytes.len() || bytes[k_end] != b'=' {
            return None;
        }
        let key = String::from_utf8_lossy(&bytes[k_start..k_end]).to_string();
        let vlen_start = k_end + 1;
        let colon2 = bytes[vlen_start..].iter().position(|&b| b == b':')? + vlen_start;
        let vlen: usize = std::str::from_utf8(&bytes[vlen_start..colon2])
            .ok()?
            .parse()
            .ok()?;
        let v_start = colon2 + 1;
        let v_end = v_start.checked_add(vlen)?;
        if v_end > bytes.len() {
            return None;
        }
        let val = String::from_utf8_lossy(&bytes[v_start..v_end]).to_string();
        map.insert(key, val);
        pos = v_end;
        if pos < bytes.len() && bytes[pos] == b'\n' {
            pos += 1;
        }
    }
    Some(map)
}

fn random_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn is_valid_shell_ident(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn append_capped(target: &mut String, chunk: &str) {
    target.push_str(chunk);
    if target.len() > MAX_RAW_OUTPUT_CHARS {
        let drain_to = target.len() - MAX_RAW_OUTPUT_CHARS;
        let boundary = target
            .char_indices()
            .map(|(i, _)| i)
            .find(|&i| i >= drain_to)
            .unwrap_or(target.len());
        target.drain(..boundary);
    }
}

fn find_executable(command: &str) -> Option<PathBuf> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    if path.components().count() > 1 {
        return is_executable_file(&path).then_some(path);
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if is_saint_shim_dir(&dir) {
                continue;
            }
            let candidate = dir.join(trimmed);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    // Check common install directories in case PATH wasn't hydrated yet.
    for extra in ["/usr/local/bin", "/opt/homebrew/bin"] {
        let candidate = PathBuf::from(extra).join(trimmed);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        for rel in [".local/bin", "bin"] {
            let candidate = PathBuf::from(&home).join(rel).join(trimmed);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Detects whether a git/CLI stderr message indicates an expired GitLab session.
pub fn is_gitlab_session_expired_error(message: &str) -> bool {
    let normalized = message.to_lowercase();
    normalized.contains("phiên gitlab hết hạn")
        || normalized.contains("gitlab-login")
        || (normalized.contains("gitlab")
            && (normalized.contains("session expired")
                || normalized.contains("authentication failed")
                || normalized.contains("http basic: access denied")))
}

/// Parses an expiry timestamp from `gitlab-login` output (`ISO-8601`, `tới HH:MM`, `until HH:MM`,
/// `expires at HH:MM`). Falls back to `now + 2h` when no explicit timestamp is present.
pub fn parse_gitlab_expiry_iso(text: &str, now: DateTime<Utc>) -> String {
    // Look for ISO-8601 tokens first.
    for raw_tok in text.split_whitespace() {
        let tok = raw_tok
            .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '"' | '\'' | ',' | ';'));
        if tok.len() >= 16 && tok.contains('T') {
            if let Ok(dt) = DateTime::parse_from_rfc3339(tok) {
                return dt
                    .with_timezone(&Utc)
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            }
        }
    }

    // Look for `tới|đến|until|expires [at] HH:MM`.
    let lower = text.to_lowercase();
    for marker in ["expires at ", "expires ", "until ", "tới ", "đến "] {
        if let Some(pos) = lower.find(marker) {
            let after = lower[pos + marker.len()..].trim_start();
            let token = after
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| !c.is_ascii_digit() && c != ':');
            if let Some((h_str, m_str)) = token.split_once(':') {
                if let (Ok(h), Ok(m)) = (h_str.parse::<u32>(), m_str.parse::<u32>()) {
                    if h <= 23 && m <= 59 {
                        let local_now = now.with_timezone(&Local);
                        if let Some(naive_time) = NaiveTime::from_hms_opt(h, m, 0) {
                            let mut date = local_now.date_naive();
                            let naive_dt = date.and_time(naive_time);
                            if let Some(mut candidate) = Local
                                .from_local_datetime(&naive_dt)
                                .earliest()
                                .map(|dt| dt.with_timezone(&Utc))
                            {
                                if candidate <= now - chrono::Duration::seconds(60) {
                                    if let Some(next_day) = date.succ_opt() {
                                        date = next_day;
                                        if let Some(next_dt) = Local
                                            .from_local_datetime(&date.and_time(naive_time))
                                            .earliest()
                                        {
                                            candidate = next_dt.with_timezone(&Utc);
                                        }
                                    }
                                }
                                return candidate
                                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                            }
                        }
                    }
                }
            }
        }
    }

    (now + chrono::Duration::seconds(DEFAULT_SESSION_TTL_SECS))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Validates and normalizes a GitLab instance URL to its `scheme://host[:port]` origin.
pub fn normalize_gitlab_url(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        ("http", r)
    } else if trimmed.contains("://") {
        return None;
    } else {
        ("https", trimmed)
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped.find(']')?;
        let host_part = &authority[..=end + 1];
        let after = &authority[end + 2..];
        let port = if let Some(p) = after.strip_prefix(':') {
            let _: u16 = p.parse().ok()?;
            Some(p)
        } else if after.is_empty() {
            None
        } else {
            return None;
        };
        (host_part, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let _: u16 = p.parse().ok()?;
        (h, Some(p))
    } else {
        (authority, None)
    };
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '[' | ']' | ':'))
    {
        return None;
    }
    let normalized_host = match port {
        Some(p) if !((scheme == "https" && p == "443") || (scheme == "http" && p == "80")) => {
            format!("{}:{p}", host.to_ascii_lowercase())
        }
        _ => host.to_ascii_lowercase(),
    };
    let origin = format!("{scheme}://{normalized_host}");
    Some((origin, normalized_host))
}

/// Extracts a verification URL and device/user code from `gitlab-login` output.
/// Safe on arbitrary Unicode (Vietnamese/English prompts).
pub fn parse_gitlab_device_prompt(raw: &str) -> (Option<String>, Option<String>) {
    let verification_url = raw
        .split_whitespace()
        .find(|tok| tok.starts_with("https://") || tok.starts_with("http://"))
        .map(|tok| {
            tok.trim_matches(|c: char| {
                matches!(
                    c,
                    '"' | '\'' | '<' | '>' | '(' | ')' | '.' | ',' | ';' | ':'
                )
            })
            .to_string()
        })
        .filter(|s| !s.is_empty());

    let mut user_code: Option<String> = None;
    for line in raw.lines() {
        let lower = line.to_lowercase();
        for marker in [
            "user code:",
            "user code=",
            "code:",
            "code=",
            "mã xác nhận:",
            "mã xác thực:",
            "mã:",
        ] {
            if let Some(pos) = lower.find(marker) {
                // Index into `lower` (never `line`) to guarantee UTF-8 char boundary safety.
                let after = lower[pos + marker.len()..].trim_start();
                if let Some(tok) = after.split_whitespace().next() {
                    let clean = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
                    if clean.len() >= 4 && clean.len() <= 20 {
                        user_code = Some(clean.to_ascii_uppercase());
                        break;
                    }
                }
            }
        }
        if user_code.is_some() {
            break;
        }
    }
    if user_code.is_none() {
        for tok in raw.split_whitespace() {
            let clean = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
            let bytes = clean.as_bytes();
            if bytes.len() == 9
                && bytes[4] == b'-'
                && bytes[..4]
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                && bytes[5..]
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                user_code = Some(clean.to_string());
                break;
            }
        }
    }
    (verification_url, user_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a script the test just wrote. Another test forking at that moment can still hold
    /// the file open for writing, and `exec` then fails with ETXTBSY; retry until it closes.
    #[cfg(unix)]
    fn output_of(cmd: &mut std::process::Command) -> std::process::Output {
        for _ in 0..100 {
            match cmd.output() {
                Err(err) if err.raw_os_error() == Some(ETXTBSY) => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                // The shell reports the same for a script it starts itself.
                Ok(output) if String::from_utf8_lossy(&output.stderr).contains("busy") => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                result => return result.unwrap(),
            }
        }
        panic!("script stayed busy");
    }

    /// `ETXTBSY` on Linux and macOS.
    #[cfg(unix)]
    const ETXTBSY: i32 = 26;

    #[cfg(unix)]
    #[test]
    fn shim_skips_inherited_runners_and_aliases() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&tmp).unwrap();
        let active = tmp.join("saint-gitlab-git-shim-1-abcd");
        let stale = tmp.join("saint-gitlab-git-shim-2-abcd");
        let alias = tmp.join("legacy");
        let real = tmp.join("real bin");
        for dir in [&active, &stale, &real] {
            std::fs::create_dir(dir).unwrap();
        }
        symlink(&stale, &alias).unwrap();
        std::fs::write(stale.join("git-shim.mjs"), "").unwrap();
        let inherited = format!(
            "{}//:{}:{}",
            stale.display(),
            active.display(),
            real.display()
        );
        assert_eq!(
            shim_path(active.to_str(), &inherited),
            format!("{}:{}", active.display(), real.display())
        );
        assert_eq!(shim_path(None, &inherited), real.to_str().unwrap());
        assert_eq!(shim_path(None, "/bin::/usr/bin"), "/bin::/usr/bin");
        for name in ["git", "gitlab-login", "glab"] {
            for (dir, script) in [
                (&active, build_posix_shim_wrapper(&active, name)),
                (&stale, "#!/bin/sh\nexit 99".to_owned()),
                (&real, "#!/bin/sh\nprintf '%s' \"$1\"".to_owned()),
            ] {
                let file = dir.join(name);
                std::fs::write(&file, script).unwrap();
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let mut cmd = std::process::Command::new(active.join(name));
            cmd.env_clear().arg("two words");
            let bad = format!("{}:{}", alias.display(), inherited);
            let result = output_of(cmd.env("PATH", bad));
            assert!(result.status.success());
            assert_eq!(result.stdout, b"two words");
            let result = output_of(cmd.env("PATH", &stale));
            assert_eq!(result.status.code(), Some(127));
            let result = std::process::Command::new("/bin/sh")
                .env_clear()
                .args([
                    "-c",
                    "export SAINT_GITLAB_SHIM_EXEC_PID=\"$2:$$\"; exec \"$1\"",
                    "test",
                ])
                .arg(active.join(name))
                .arg(name)
                .output()
                .unwrap();
            assert_eq!(result.status.code(), Some(126));
            // Independent fuse keeps the test bounded even if the shim regresses.
            std::fs::write(
                real.join(name),
                r#"#!/bin/sh
[ "$1" -lt 12 ] || exit 99
"$TEST_SHIM" "$(($1 + 1))"
exit $?
"#,
            )
            .unwrap();
            let result = output_of(
                std::process::Command::new(active.join(name))
                    .env_clear()
                    .env("TEST_SHIM", active.join(name))
                    .env("PATH", &real)
                    .arg("0"),
            );
            assert_eq!(result.status.code(), Some(126));
            assert!(String::from_utf8_lossy(&result.stderr).contains("recursion limit"));
        }
        std::fs::remove_dir_all(tmp).unwrap();
    }

    /// `gitlab-login run git …` execs git in its own process, so both wrappers see one PID.
    #[cfg(unix)]
    #[test]
    fn a_wrapper_may_exec_another_wrapped_command() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let active = tmp.join("saint-gitlab-git-shim-1-abcd");
        let real = tmp.join("real");
        for dir in [&active, &real] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for (file, script) in [
            (active.join("git"), build_posix_shim_wrapper(&active, "git")),
            (
                active.join("gitlab-login"),
                build_posix_shim_wrapper(&active, "gitlab-login"),
            ),
            (
                real.join("gitlab-login"),
                "#!/bin/sh\nshift\nexec \"$@\"\n".to_owned(),
            ),
            (
                real.join("git"),
                "#!/bin/sh\nprintf 'git %s' \"$1\"\n".to_owned(),
            ),
        ] {
            std::fs::write(&file, script).unwrap();
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let result = output_of(
            std::process::Command::new(active.join("gitlab-login"))
                .env_clear()
                .env("PATH", format!("{}:{}", active.display(), real.display()))
                .args(["run", "git", "pull"]),
        );
        assert_eq!(String::from_utf8_lossy(&result.stderr), "");
        assert_eq!(result.stdout, b"git pull");
        // Two wrapped commands that exec each other share a PID forever; the depth stops them.
        std::fs::write(real.join("git"), "#!/bin/sh\nexec gitlab-login run git\n").unwrap();
        let result = output_of(
            std::process::Command::new(active.join("git"))
                .env_clear()
                .env("PATH", format!("{}:{}", active.display(), real.display())),
        );
        assert_eq!(result.status.code(), Some(126));
        assert!(String::from_utf8_lossy(&result.stderr).contains("recursion limit"));
        std::fs::remove_dir_all(tmp).unwrap();
    }

    /// W22: with `gitlab-login` installed but no `glab`, the TypeScript runner fell back to the
    /// bare name, found its own wrapper first on PATH and spawned itself without end. The Rust
    /// wrapper must answer "not found" at once, also when an old TypeScript shim directory or a
    /// version-manager shim that re-resolves `glab` through PATH sits next to it.
    #[cfg(unix)]
    #[test]
    fn glab_without_a_real_binary_fails_fast_instead_of_nesting() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let active = tmp.join("saint-gitlab-git-shim-1-abcd");
        let old_ts = tmp.join("saint-gitlab-git-shim-2-abcd");
        let manager = tmp.join("manager shims");
        let log = tmp.join("calls.log");
        for dir in [&active, &old_ts, &manager] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let write = |file: PathBuf, script: String| {
            std::fs::write(&file, script).unwrap();
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        let log_q = shell_quote(&log.to_string_lossy());
        // Every script records its call and stops after 20, so a regression cannot hang.
        let fuse =
            format!("echo \"$_who\" >> {log_q}\n[ \"$(wc -l < {log_q})\" -lt 20 ] || exit 99\n");
        let logged = build_posix_shim_wrapper(&active, "glab").replacen(
            "#!/bin/sh\n",
            &format!("#!/bin/sh\n_who=saint\n{fuse}"),
            1,
        );
        write(active.join("glab"), logged);
        // A TypeScript server started under Saint: its runner skips its own directory and runs
        // the next `glab` on PATH.
        std::fs::write(old_ts.join("git-shim.mjs"), "").unwrap();
        let without = |dir: &Path| {
            format!(
                "PATH=$(printf %s \"$PATH\" | tr ':' '\\n' | grep -vxF {} | paste -sd: -)",
                shell_quote(&dir.to_string_lossy())
            )
        };
        write(
            old_ts.join("glab"),
            format!(
                "#!/bin/sh\n_who=old-ts\n{fuse}{} exec glab \"$@\"\n",
                without(&old_ts)
            ),
        );
        // A version-manager shim: drops its own directory and re-resolves in a child.
        write(
            manager.join("glab"),
            format!(
                "#!/bin/sh\n_who=manager\n{fuse}{} glab \"$@\"\nexit $?\n",
                without(&manager)
            ),
        );
        let system = "/usr/bin:/bin";
        for (label, path) in [
            (
                "shim first",
                format!("{}:{}:{system}", active.display(), old_ts.display()),
            ),
            (
                "ts server first",
                format!("{}:{}:{system}", old_ts.display(), active.display()),
            ),
            (
                "manager after",
                format!("{}:{}:{system}", active.display(), manager.display()),
            ),
            (
                "manager first",
                format!("{}:{}:{system}", manager.display(), active.display()),
            ),
        ] {
            let _ = std::fs::remove_file(&log);
            let started = std::time::Instant::now();
            let result = output_of(
                std::process::Command::new("/bin/sh")
                    .env_clear()
                    .env("PATH", &path)
                    .args(["-c", "glab --version"]),
            );
            let calls = std::fs::read_to_string(&log).unwrap_or_default();
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert_eq!(
                result.status.code(),
                Some(127),
                "{label}: {stderr} / {calls}"
            );
            assert!(
                stderr.contains("glab: command not found"),
                "{label}: {stderr}"
            );
            assert!(
                calls.lines().filter(|line| *line == "saint").count() <= 2,
                "{label}: nested {calls}"
            );
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "{label}: took {:?}",
                started.elapsed()
            );
        }
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn normalizes_valid_and_rejects_invalid_gitlab_urls() {
        assert_eq!(
            normalize_gitlab_url("gitlab.company.com/group/repo"),
            Some((
                "https://gitlab.company.com".to_string(),
                "gitlab.company.com".to_string()
            ))
        );
        assert_eq!(
            normalize_gitlab_url("http://gitlab.local:8080/"),
            Some((
                "http://gitlab.local:8080".to_string(),
                "gitlab.local:8080".to_string()
            ))
        );
        assert_eq!(normalize_gitlab_url("ftp://gitlab.example.com"), None);
        assert_eq!(normalize_gitlab_url("https://bad url"), None);
    }

    #[test]
    fn parses_device_prompt_url_and_code_including_vietnamese() {
        let (url, code) = parse_gitlab_device_prompt(
            "Mở https://gitlab.example.com/oauth/authorize và nhập Mã xác nhận: AB12-CD34.",
        );
        assert_eq!(
            url.as_deref(),
            Some("https://gitlab.example.com/oauth/authorize")
        );
        assert_eq!(code.as_deref(), Some("AB12-CD34"));
    }

    #[tokio::test]
    async fn cancel_login_emits_valid_status_and_cancels_pending() {
        let runtime = GitLabAuthRuntime::with_command("nonexistent-gitlab-login-binary-xyz".into());
        let (tx, mut rx) = broadcast::channel(8);

        let started = runtime
            .start_login(
                Some("client-a"),
                Some("https://gitlab.example.com"),
                Some(&tx),
            )
            .await;
        assert_eq!(started["available"], false);
        assert_eq!(started["authenticated"], false);
        assert!(started["lastError"]
            .as_str()
            .unwrap()
            .contains("not installed"));
        let ev = rx.try_recv().expect("start_login emitted event");
        assert_eq!(ev["status"]["available"], false);

        let cancelled = runtime.cancel_login(Some("client-a"), Some(&tx)).await;
        assert_eq!(cancelled["available"], false);
        assert_eq!(cancelled["pendingFlow"], Value::Null);
        let ev2 = rx.try_recv().expect("cancel_login emitted event");
        assert_eq!(ev2["status"]["pendingFlow"], Value::Null);
        let logged_out = runtime.logout(Some("client-a"), Some(&tx)).await;
        assert_eq!(logged_out["lastError"], started["lastError"]);
        assert_eq!(rx.try_recv().unwrap()["status"], logged_out);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn login_captures_env_delta_without_leaking_secrets_into_raw_output() {
        let dir = std::env::temp_dir().join(format!("saint-gitlab-test-{}", random_hex(4)));
        std::fs::create_dir_all(&dir).unwrap();
        let fake_cli = dir.join("fake-gitlab-login");
        let script = r#"#!/bin/sh
if [ "$1" = "login" ]; then
  echo "Open https://gitlab.corp.test/oauth/device and enter code: ZX99-QW12" >&2
  echo "export GITLAB_TOKEN='super-secret-token-value'"
  echo "export GITLAB_URL='https://gitlab.corp.test'"
  exit 0
fi
if [ "$1" = "status" ]; then
  echo "Authenticated until 2099-01-01T00:00:00Z"
  exit 0
fi
if [ "$1" = "logout" ]; then
  echo "unset GITLAB_TOKEN"
  exit 0
fi
"#;
        std::fs::write(&fake_cli, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        let runtime = GitLabAuthRuntime::with_command(fake_cli.to_string_lossy().to_string());
        let mut sub = runtime.subscribe();
        let started = runtime.start_login(Some("user-1"), None, None).await;
        assert_eq!(started["available"], true);

        // Wait until authenticated event arrives.
        let mut final_status = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok((scope_k, ev))) =
                tokio::time::timeout(Duration::from_millis(200), sub.recv()).await
            {
                assert_eq!(scope_k, "user-1");
                if ev["status"]["authenticated"] == Value::Bool(true) {
                    final_status = Some(ev["status"].clone());
                    break;
                }
            }
        }
        let st = final_status.expect("login should complete and authenticate");
        assert_eq!(st["authenticated"], true);
        assert_eq!(st["gitlabUrl"], "https://gitlab.corp.test");
        assert_eq!(st["statusText"], "gitlab.corp.test · in-memory token only");
        assert!(!st.to_string().contains("super-secret-token-value"));

        // Verify env captured in memory for scope "user-1", isolated from "user-2".
        let env1 = runtime.active_env_for_scope(Some("user-1"));
        assert_eq!(
            env1.get("GITLAB_TOKEN").map(String::as_str),
            Some("super-secret-token-value")
        );
        let env2 = runtime.active_env_for_scope(Some("user-2"));
        assert!(env2.is_empty());

        // Verify logout clears memory.
        let after_logout = runtime.logout(Some("user-1"), None).await;
        assert_eq!(after_logout["authenticated"], false);
        assert!(runtime.active_env_for_scope(Some("user-1")).is_empty());

        runtime.dispose_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
