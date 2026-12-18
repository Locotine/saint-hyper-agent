//! In-memory GitLab CLI login session runtime (`gitLabAuth.*` RPCs).
//!
//! Mirrors the original `GitLabLoginSessionService`: tracks whether
//! `gitlab-login` is available on the host, spawns and monitors interactive
//! device-code login flows, supports cancellation and logout, and broadcasts
//! `GitLabAuthEvent { status }` updates on `EventBus::gitlab_auth`.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, broadcast, oneshot};

const DEFAULT_SESSION_TTL_SECS: i64 = 2 * 60 * 60;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RAW_OUTPUT_CHARS: usize = 4096;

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
struct GitLabSessionState {
    authenticated: bool,
    expired: bool,
    expires_at: Option<String>,
    gitlab_url: Option<String>,
    status_text: Option<String>,
    last_error: Option<String>,
    pending: Option<PendingLoginHandle>,
}

pub struct GitLabAuthRuntime {
    command: String,
    state: Arc<Mutex<GitLabSessionState>>,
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
        Self {
            command,
            state: Arc::new(Mutex::new(GitLabSessionState::default())),
        }
    }

    pub fn is_available(&self) -> bool {
        find_executable(&self.command).is_some()
    }

    fn build_status(available: bool, state: &mut GitLabSessionState) -> Value {
        // Expire stale session if expires_at is in the past.
        if state.authenticated {
            if let Some(exp) = state.expires_at.as_deref() {
                if let Ok(ts) = DateTime::parse_from_rfc3339(exp) {
                    if ts.with_timezone(&Utc) <= Utc::now() {
                        state.authenticated = false;
                        state.expired = true;
                    }
                }
            }
        }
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
            "authenticated": state.authenticated,
            "expired": state.expired,
            "expiresAt": state.expires_at,
            "gitlabUrl": state.gitlab_url,
            "statusText": state.status_text,
            "pendingFlow": pending_flow,
            "lastError": state.last_error,
        })
    }

    fn emit_status(
        events: &broadcast::Sender<Value>,
        available: bool,
        state: &mut GitLabSessionState,
    ) -> Value {
        let status = Self::build_status(available, state);
        let _ = events.send(json!({ "status": status }));
        status
    }

    pub async fn status(&self) -> Value {
        let available = self.is_available();
        let mut guard = self.state.lock().await;
        Self::build_status(available, &mut guard)
    }

    pub async fn start_login(
        &self,
        raw_gitlab_url: Option<&str>,
        events: &broadcast::Sender<Value>,
    ) -> Value {
        let available = self.is_available();
        let mut guard = self.state.lock().await;
        if !available {
            guard.last_error = Some(format!(
                "Command \"{}\" is not installed on this host.",
                self.command
            ));
            return Self::emit_status(events, false, &mut guard);
        }
        if guard.pending.is_some() {
            return Self::build_status(true, &mut guard);
        }

        let trimmed_url = raw_gitlab_url.map(str::trim).unwrap_or("");
        if !trimmed_url.is_empty() {
            match normalize_gitlab_url(trimmed_url) {
                Some((origin, _host)) => {
                    guard.gitlab_url = Some(origin);
                }
                None => {
                    guard.last_error = Some(
                        "Invalid GitLab URL. Enter an http:// or https:// URL (e.g. https://gitlab.example.com)."
                            .to_string(),
                    );
                    return Self::emit_status(events, true, &mut guard);
                }
            }
        }

        guard.last_error = None;
        let started_at = now_iso();
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        guard.pending = Some(PendingLoginHandle {
            snapshot: PendingLoginSnapshot {
                verification_url: None,
                user_code: None,
                raw_output: String::new(),
                started_at: started_at.clone(),
            },
            cancel_tx: Some(cancel_tx),
        });
        let gitlab_url = guard.gitlab_url.clone();
        let initial_status = Self::emit_status(events, true, &mut guard);
        drop(guard);

        let command = self.command.clone();
        let state_arc = self.state.clone();
        let events_tx = events.clone();

        tokio::spawn(async move {
            let mut cmd = Command::new(&command);
            cmd.arg("login")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            if let Some(ref url) = gitlab_url {
                cmd.env("GITLAB_URL", url);
            }
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(err) => {
                    let mut g = state_arc.lock().await;
                    g.pending = None;
                    g.last_error = Some(format!("Failed to start {command}: {err}"));
                    Self::emit_status(&events_tx, true, &mut g);
                    return;
                }
            };

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let (line_tx, mut line_rx) = tokio::sync::mpsc::channel::<String>(64);
            if let Some(out) = stdout {
                let tx = line_tx.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(out).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if tx.send(line).await.is_err() {
                            break;
                        }
                    }
                });
            }
            if let Some(err_stream) = stderr {
                let tx = line_tx.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(err_stream).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if tx.send(line).await.is_err() {
                            break;
                        }
                    }
                });
            }
            drop(line_tx);

            let timeout = tokio::time::sleep(LOGIN_TIMEOUT);
            tokio::pin!(timeout);

            loop {
                tokio::select! {
                    _ = &mut cancel_rx => {
                        let _ = child.kill().await;
                        return;
                    }
                    _ = &mut timeout => {
                        let _ = child.kill().await;
                        let mut g = state_arc.lock().await;
                        if g.pending.as_ref().is_some_and(|p| p.snapshot.started_at == started_at) {
                            g.pending = None;
                            g.last_error = Some("GitLab login timed out.".to_string());
                            Self::emit_status(&events_tx, true, &mut g);
                        }
                        return;
                    }
                    maybe_line = line_rx.recv() => {
                        match maybe_line {
                            Some(line) => {
                                let mut g = state_arc.lock().await;
                                if let Some(ref mut pending) = g.pending {
                                    if pending.snapshot.started_at == started_at {
                                        append_capped(&mut pending.snapshot.raw_output, &line);
                                        append_capped(&mut pending.snapshot.raw_output, "\n");
                                        let (url, code) = parse_gitlab_device_prompt(&pending.snapshot.raw_output);
                                        if url.is_some() {
                                            pending.snapshot.verification_url = url;
                                        }
                                        if code.is_some() {
                                            pending.snapshot.user_code = code;
                                        }
                                        Self::emit_status(&events_tx, true, &mut g);
                                    }
                                }
                            }
                            None => break,
                        }
                    }
                }
            }

            let exit = child.wait().await;
            let mut g = state_arc.lock().await;
            let raw_output = g
                .pending
                .as_ref()
                .filter(|p| p.snapshot.started_at == started_at)
                .map(|p| p.snapshot.raw_output.clone());
            let Some(raw_output) = raw_output else {
                // Already cancelled before exit.
                return;
            };
            g.pending = None;
            match exit {
                Ok(status) if status.success() => {
                    g.authenticated = true;
                    g.expired = false;
                    g.last_error = None;
                    g.expires_at = Some(
                        (Utc::now() + chrono::Duration::seconds(DEFAULT_SESSION_TTL_SECS))
                            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    );
                    let trimmed = raw_output.trim();
                    g.status_text = Some(if trimmed.is_empty() {
                        "Authenticated with GitLab.".to_string()
                    } else {
                        trimmed.to_string()
                    });
                }
                Ok(status) => {
                    let detail = raw_output.trim();
                    g.last_error = Some(if detail.is_empty() {
                        format!(
                            "GitLab login failed with exit code {}.",
                            status.code().unwrap_or(-1)
                        )
                    } else {
                        detail.to_string()
                    });
                }
                Err(err) => {
                    g.last_error = Some(format!("GitLab login process error: {err}"));
                }
            }
            Self::emit_status(&events_tx, true, &mut g);
        });

        initial_status
    }

    pub async fn cancel_login(&self, events: &broadcast::Sender<Value>) -> Value {
        let available = self.is_available();
        let mut guard = self.state.lock().await;
        if let Some(mut pending) = guard.pending.take() {
            if let Some(tx) = pending.cancel_tx.take() {
                let _ = tx.send(());
            }
        }
        Self::emit_status(events, available, &mut guard)
    }

    pub async fn logout(&self, events: &broadcast::Sender<Value>) -> Value {
        let available = self.is_available();
        let was_authenticated = {
            let mut guard = self.state.lock().await;
            if let Some(mut pending) = guard.pending.take() {
                if let Some(tx) = pending.cancel_tx.take() {
                    let _ = tx.send(());
                }
            }
            let was = guard.authenticated;
            guard.authenticated = false;
            guard.expired = false;
            guard.expires_at = None;
            guard.status_text = None;
            guard.last_error = None;
            was
        };

        if available && was_authenticated {
            let command = self.command.clone();
            let _ = tokio::time::timeout(LOGOUT_TIMEOUT, async move {
                let _ = Command::new(&command)
                    .arg("logout")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
            })
            .await;
        }

        let mut guard = self.state.lock().await;
        Self::emit_status(events, available, &mut guard)
    }
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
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
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(trimmed);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &std::path::Path) -> bool {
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
pub fn parse_gitlab_device_prompt(raw: &str) -> (Option<String>, Option<String>) {
    let verification_url = raw
        .split_whitespace()
        .find(|tok| tok.starts_with("https://") || tok.starts_with("http://"))
        .map(|tok| {
            tok.trim_matches(|c: char| matches!(c, '"' | '\'' | '<' | '>' | '(' | ')' | '.' | ',' | ';' | ':'))
                .to_string()
        })
        .filter(|s| !s.is_empty());

    let mut user_code: Option<String> = None;
    for line in raw.lines() {
        let lower = line.to_lowercase();
        for marker in ["user code:", "user code=", "code:", "code=", "mã xác nhận:", "mã xác thực:", "mã:"] {
            if let Some(pos) = lower.find(marker) {
                let after = line[pos + marker.len()..].trim();
                if let Some(tok) = after.split_whitespace().next() {
                    let clean = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
                    if clean.len() >= 4 && clean.len() <= 20 {
                        user_code = Some(clean.to_string());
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
                && bytes[..4].iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                && bytes[5..].iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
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
    fn parses_device_prompt_url_and_code() {
        let (url, code) = parse_gitlab_device_prompt(
            "Open https://gitlab.example.com/oauth/authorize and enter user code: AB12-CD34.",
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

        let started = runtime.start_login(Some("https://gitlab.example.com"), &tx).await;
        assert_eq!(started["available"], false);
        assert_eq!(started["authenticated"], false);
        assert!(started["lastError"].as_str().unwrap().contains("not installed"));
        let ev = rx.try_recv().expect("start_login emitted event");
        assert_eq!(ev["status"]["available"], false);

        let cancelled = runtime.cancel_login(&tx).await;
        assert_eq!(cancelled["available"], false);
        assert_eq!(cancelled["pendingFlow"], Value::Null);
        let ev2 = rx.try_recv().expect("cancel_login emitted event");
        assert_eq!(ev2["status"]["pendingFlow"], Value::Null);
    }
}
