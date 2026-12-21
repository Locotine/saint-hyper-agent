//! Generic streaming CLI provider adapter for Saint providers
//! (`cursor`, `devin`, `antigravity`, `grok`, `droid`, `opencode`, `pi`, `omp`)
//! plus PATH binary discovery, dynamic model parsing & status reporting for all 10 providers.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::{Duration, Instant};

use saint_contracts::{ProviderKind, get_primary_effort_option_key};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::{ProviderAdapter, ProviderError, ProviderEvent, StartTurnRequest};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderReasoningEffortInfo {
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModelInfo {
    pub slug: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supported_reasoning_efforts: Option<Vec<ProviderReasoningEffortInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_fast_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_thinking_toggle: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_auto_mode: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStatusInfo {
    pub provider: ProviderKind,
    pub driver: ProviderKind,
    pub instance_id: String,
    pub display_name: String,
    pub name: String,
    pub binary: String,
    pub enabled: bool,
    pub installed: bool,
    pub available: bool,
    pub availability: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    pub status: String,
    pub auth_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_auto_runtime_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_runtime_mode_binary_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice_transcription_available: Option<bool>,
    pub checked_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub models: Vec<ProviderModelInfo>,
}

pub fn resolve_antigravity_cli_model_label(model: &str, effort: Option<&str>) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.ends_with(')') || (!trimmed.contains(' ') && trimmed.contains('-')) {
        return trimmed.to_string();
    }
    let normalized_eff = effort
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| !e.is_empty() && e != "auto");
    let Some(chosen) = normalized_eff else {
        return trimmed.to_string();
    };
    let label = match chosen.as_str() {
        "none" => "None",
        "minimal" => "Minimal",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "XHigh",
        "max" => "Max",
        _ => return trimmed.to_string(),
    };
    format!("{trimmed} ({label})")
}

pub struct GenericCliAdapter {
    kind: ProviderKind,
    binary: String,
    display_name: String,
}

impl GenericCliAdapter {
    pub fn new(
        kind: ProviderKind,
        binary: impl Into<String>,
        display_name: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            binary: binary.into(),
            display_name: display_name.into(),
        }
    }

    pub fn display_name(&self) -> &str {
        &self.display_name
    }
}

impl ProviderAdapter for GenericCliAdapter {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    fn binary_name(&self) -> &str {
        &self.binary
    }

    fn start_turn(
        &self,
        request: StartTurnRequest,
        events_tx: mpsc::Sender<ProviderEvent>,
    ) -> Pin<Box<dyn Future<Output = Result<(), ProviderError>> + Send + '_>> {
        Box::pin(async move {
            let effort_key = get_primary_effort_option_key(self.kind);
            let effort = request
                .model_selection
                .options
                .as_ref()
                .and_then(|m| m.get(effort_key))
                .and_then(Value::as_str)
                .filter(|e| !e.is_empty() && *e != "auto")
                .map(ToString::to_string);

            let executable = resolve_binary_path(&self.binary)
                .unwrap_or_else(|| PathBuf::from(&self.binary));
            let mut cmd = Command::new(&executable);
            #[cfg(windows)]
            cmd.creation_flags(0x0800_0000);
            cmd.current_dir(&request.cwd)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            match self.kind {
                ProviderKind::Opencode => {
                    cmd.args(["run", "--model", &request.model_selection.model]);
                    if let Some(v) = effort {
                        cmd.args(["--variant", &v]);
                    }
                    cmd.arg(&request.prompt);
                }
                ProviderKind::Cursor => {
                    cmd.args(["--print", "--model", &request.model_selection.model]);
                    cmd.arg(&request.prompt);
                }
                ProviderKind::Antigravity => {
                    let cli_model = resolve_antigravity_cli_model_label(
                        &request.model_selection.model,
                        effort.as_deref(),
                    );
                    cmd.args([
                        "--new-project",
                        "--dangerously-skip-permissions",
                        "--model",
                        &cli_model,
                        "--output-format",
                        "stream-json",
                        "-p",
                        &request.prompt,
                    ]);
                }
                _ => {
                    cmd.args(["--model", &request.model_selection.model]);
                    if let Some(e) = effort {
                        if e != "auto" {
                            cmd.args(["--reasoning-effort", &e]);
                        }
                    }
                    cmd.arg(&request.prompt);
                }
            }

            // Stop the whole tree (npm shim -> node) with the child, not just the shim.
            let (mut child, _tree) = crate::process_tree::spawn(&mut cmd).map_err(|err| {
                ProviderError::Process(format!(
                    "{} ({}) is not installed or not executable: {err}",
                    self.display_name, self.binary
                ))
            })?;

            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| ProviderError::Process("missing provider stdout".into()))?;
            let mut lines = BufReader::new(stdout).lines();
            let mut emitted_any = false;
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                emitted_any = true;
                let delta = if let Ok(val) = serde_json::from_str::<Value>(&line) {
                    val.get("text")
                        .or_else(|| val.get("delta"))
                        .or_else(|| val.get("content"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("{line}\n"))
                } else {
                    format!("{line}\n")
                };
                let _ = events_tx
                    .send(ProviderEvent::TextDelta {
                        turn_id: request.turn_id.clone(),
                        delta,
                    })
                    .await;
            }

            let status = child
                .wait()
                .await
                .map_err(|e| ProviderError::Process(e.to_string()))?;
            if status.success() || emitted_any {
                let _ = events_tx
                    .send(ProviderEvent::TurnCompleted {
                        turn_id: request.turn_id,
                    })
                    .await;
                Ok(())
            } else {
                let msg = format!(
                    "{} exited with status {:?}",
                    self.display_name,
                    status.code()
                );
                let _ = events_tx
                    .send(ProviderEvent::TurnFailed {
                        turn_id: request.turn_id,
                        message: msg.clone(),
                    })
                    .await;
                Err(ProviderError::Process(msg))
            }
        })
    }
}

pub fn resolve_user_home() -> PathBuf {
    #[cfg(windows)]
    let candidates = ["USERPROFILE", "HOME"];
    #[cfg(not(windows))]
    let candidates = ["HOME", "USERPROFILE"];
    for key in candidates {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
    }
    PathBuf::from(".")
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return resolve_user_home().join(rest);
    }
    PathBuf::from(raw)
}

fn fallback_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let home_path = resolve_user_home();
    if home_path != Path::new(".") {
        dirs.push(home_path.join(".gemini/antigravity-cli/bin"));
        dirs.push(home_path.join(".local/bin"));
        dirs.push(home_path.join(".claude/local"));
        dirs.push(home_path.join(".cargo/bin"));
        dirs.push(home_path.join(".bun/bin"));
        dirs.push(home_path.join(".npm-global/bin"));
        dirs.push(home_path.join(".local/share/pnpm"));
        dirs.push(home_path.join(".local/share/mise/shims"));
        dirs.push(home_path.join(".volta/bin"));
        dirs.push(home_path.join(".asdf/shims"));
        dirs.push(home_path.join(".fnm/current/bin"));
        dirs.push(home_path.join("go/bin"));
        dirs.push(home_path.join("bin"));

        let nvm_versions = home_path.join(".nvm/versions/node");
        if let Ok(rd) = std::fs::read_dir(&nvm_versions) {
            let mut versions: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path().join("bin"))
                .filter(|p| p.is_dir())
                .collect();
            versions.sort();
            if let Some(latest) = versions.pop() {
                dirs.push(latest);
            }
        }
    }
    #[cfg(windows)]
    {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let base = PathBuf::from(local_app_data.trim());
            if !base.as_os_str().is_empty() {
                dirs.push(base.join("Programs").join("antigravity-cli"));
                dirs.push(base.join("antigravity-cli").join("bin"));
                dirs.push(base.join("Programs").join("cursor-agent"));
                dirs.push(base.join("Programs").join("devin"));
            }
        }
        if let Ok(app_data) = std::env::var("APPDATA") {
            let base = PathBuf::from(app_data.trim());
            if !base.as_os_str().is_empty() {
                dirs.push(base.join("npm"));
            }
        }
    }
    #[cfg(unix)]
    {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/opt/homebrew/sbin"));
        dirs.push(PathBuf::from("/opt/homebrew/opt/rustup/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs.push(PathBuf::from("/usr/local/sbin"));
    }
    dirs
}

pub fn resolve_binary_path(binary: &str) -> Option<PathBuf> {
    let trimmed = binary.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Windows tries real launchers first: npm installs an extensionless POSIX shell shim
    // (`codex`) next to `codex.cmd`, and spawning the shim fails with os error 193.
    #[cfg(windows)]
    let exts = [".exe", ".cmd", ".bat", ""];
    #[cfg(not(windows))]
    let exts = [""];

    let has_separator = trimmed.contains('/') || trimmed.contains('\\');
    if has_separator {
        let base = expand_tilde(trimmed);
        for ext in exts {
            let candidate = if ext.is_empty() {
                base.clone()
            } else {
                PathBuf::from(format!("{}{ext}", base.to_string_lossy()))
            };
            if candidate.is_file() && is_executable(&candidate) {
                return Some(candidate);
            }
        }
        return None;
    }

    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for ext in exts {
                let candidate = dir.join(format!("{trimmed}{ext}"));
                if candidate.is_file() && is_executable(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }

    for dir in fallback_bin_dirs() {
        for ext in exts {
            let candidate = dir.join(format!("{trimmed}{ext}"));
            if candidate.is_file() && is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

pub fn find_binary_on_path(binary: &str) -> bool {
    resolve_binary_path(binary).is_some()
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        // An extensionless file only launches when it is a PE image; script shims do not.
        if path.extension().is_some() {
            return path.exists();
        }
        let mut magic = [0u8; 2];
        std::fs::File::open(path)
            .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut magic))
            .is_ok_and(|()| magic == *b"MZ")
    }
}

fn effort_label(effort: &str) -> String {
    match effort {
        "off" => "Off".to_string(),
        "none" => "None".to_string(),
        "minimal" => "Minimal".to_string(),
        "low" => "Low".to_string(),
        "medium" => "Medium".to_string(),
        "high" => "High".to_string(),
        "xhigh" => "Extra High".to_string(),
        "max" => "Max".to_string(),
        "ultra" => "Ultra".to_string(),
        "ultrathink" => "Ultrathink".to_string(),
        "ultracode" => "Ultracode".to_string(),
        "auto" => "Auto".to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        }
    }
}

fn make_efforts(levels: &[&str]) -> Option<Vec<ProviderReasoningEffortInfo>> {
    if levels.is_empty() {
        return None;
    }
    Some(
        levels
            .iter()
            .map(|v| ProviderReasoningEffortInfo {
                value: (*v).to_string(),
                label: Some(effort_label(v)),
                description: None,
            })
            .collect(),
    )
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for nc in chars.by_ref() {
                if nc.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parses `agy models` stdout (`slug<TAB>Display Name (Effort)` or `Display Name (Effort)`)
/// matching `v1.5.12:apps/server/src/provider/Layers/AntigravityAdapter.ts:parseAntigravityModelLines`.
pub fn parse_antigravity_model_lines(output: &str) -> Vec<ProviderModelInfo> {
    const EFFORT_ORDER: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();

    for raw_line in output.lines() {
        // Spinner frames overwrite via `\r` on the same line; take the last non-empty carriage segment.
        let last_seg = raw_line
            .rsplit('\r')
            .map(strip_ansi)
            .map(|s| s.trim().to_string())
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        if last_seg.is_empty() {
            continue;
        }
        // `agy models` prints either `slug\tDisplay Name (Effort)` or `slug   Display Name (Effort)` (2+ spaces).
        let split_col = if let Some(idx) = last_seg.find('\t') {
            Some(last_seg[idx + 1..].trim())
        } else if let Some(idx) = last_seg.find("  ") {
            let left = last_seg[..idx].trim();
            let right = last_seg[idx..].trim();
            if !left.is_empty()
                && !right.is_empty()
                && !left.contains(' ')
                && left
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                Some(right)
            } else {
                None
            }
        } else {
            None
        };
        let has_slug_col = split_col.is_some();
        let label_col = split_col
            .unwrap_or_else(|| last_seg.trim_start_matches(['*', '•', '-', ' ']));
        let trimmed = label_col
            .trim_start_matches(['*', '•', '-', ' '])
            .trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if !has_slug_col
            && (trimmed.ends_with("...")
                || lower.starts_with("fetching")
                || lower.starts_with("loading")
                || lower.starts_with("available models")
                || lower.starts_with("usage:"))
        {
            continue;
        }

        let (model, effort) = if trimmed.ends_with(')') {
            if let Some(open) = trimmed.rfind(" (") {
                let m = trimmed[..open].trim().to_string();
                let e = trimmed[open + 2..trimmed.len() - 1]
                    .trim()
                    .to_ascii_lowercase();
                if !m.is_empty() && EFFORT_ORDER.contains(&e.as_str()) {
                    (m, Some(e))
                } else {
                    (trimmed.to_string(), None)
                }
            } else {
                (trimmed.to_string(), None)
            }
        } else {
            (trimmed.to_string(), None)
        };

        if !groups.contains_key(&model) {
            order.push(model.clone());
            groups.insert(model.clone(), Vec::new());
        }
        if let Some(e) = effort {
            let entry = groups.entry(model).or_default();
            if !entry.contains(&e) {
                entry.push(e);
            }
        }
    }

    order
        .into_iter()
        .map(|model| {
            let mut efforts = groups.remove(&model).unwrap_or_default();
            efforts.sort_by_key(|e| {
                EFFORT_ORDER
                    .iter()
                    .position(|x| x == &e.as_str())
                    .unwrap_or(EFFORT_ORDER.len())
            });
            let default_effort = if efforts.iter().any(|e| e == "high") {
                Some("high".to_string())
            } else if efforts.iter().any(|e| e == "medium") {
                Some("medium".to_string())
            } else {
                efforts.first().cloned()
            };
            let supported = if efforts.is_empty() {
                None
            } else {
                Some(
                    efforts
                        .iter()
                        .map(|e| ProviderReasoningEffortInfo {
                            value: e.clone(),
                            label: Some(effort_label(e)),
                            description: None,
                        })
                        .collect(),
                )
            };
            ProviderModelInfo {
                slug: model.clone(),
                name: model,
                supported_reasoning_efforts: supported,
                default_reasoning_effort: default_effort,
                supports_fast_mode: None,
                supports_thinking_toggle: None,
                supports_auto_mode: None,
            }
        })
        .collect()
}

struct CliProbeOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

fn run_cli_probe_sync(
    binary: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    timeout: Duration,
) -> Option<CliProbeOutput> {
    use std::io::Read;

    let mut cmd = std::process::Command::new(binary);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().ok()?;
    let stdout_handle = child.stdout.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = s.read_to_string(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = s.read_to_string(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break None,
        }
    };

    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let status = status?;
    Some(CliProbeOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

/// How long a Claude account probe may take. TypeScript allows 20 s for the whole health
/// check; this probe only starts the CLI and waits for its `initialize` answer.
const CLAUDE_ACCOUNT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Reads the account from a Claude stream-json session's `initialize` answer (TypeScript
/// `probeClaudeAccount`), with the discovery session's arguments: plan mode and nothing
/// persisted. It sends no prompt. `claude auth status` is avoided on purpose: it
/// can redeem a single-use refresh token that a running session still needs.
fn probe_claude_account_sync(
    binary: &Path,
    config_dir: Option<&Path>,
    timeout: Duration,
) -> Option<Value> {
    use std::io::{BufRead, Write};

    let mut cmd = std::process::Command::new(binary);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.args(crate::claude_discovery::PROBE_ARGS)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = config_dir {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
    }
    let mut child = cmd.spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let frame = crate::claude_discovery::initialize_request_line();
    if stdin
        .write_all(frame.as_bytes())
        .and_then(|()| stdin.flush())
        .is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    // Not joined: a process the CLI started can keep stdout open after the kill below.
    // The thread ends when that pipe closes and its send then goes nowhere.
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Some(outcome) = crate::claude_discovery::parse_control_response(&line) {
                let _ = tx.send(outcome.ok().and_then(|r| r.get("account").cloned()));
                return;
            }
        }
        let _ = tx.send(None);
    });
    let account = rx.recv_timeout(timeout).ok().flatten();
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    account.filter(Value::is_object)
}

/// TypeScript `claudeAuthStatusFromSessionAccount`.
fn claude_auth_status_from_account(account: &Value) -> &'static str {
    let text = |key: &str| {
        account[key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    if text("apiProvider").is_some_and(|p| p != "firstParty") {
        return "authenticated";
    }
    if account["tokenSource"].as_str() != Some("none") {
        return "authenticated";
    }
    let has_api_key = text("apiKeySource").is_some_and(|source| source != "none");
    if has_api_key || text("email").is_some() || text("subscriptionType").is_some() {
        "authenticated"
    } else {
        "unauthenticated"
    }
}

fn probe_antigravity_models_and_auth_sync(binary: &Path) -> (Vec<ProviderModelInfo>, Option<bool>) {
    let Some(out) = run_cli_probe_sync(
        binary,
        &["models"],
        &[("NO_BROWSER", "true"), ("AGY_CLI_DISABLE_AUTO_UPDATE", "true")],
        Duration::from_secs(10),
    ) else {
        return (Vec::new(), None);
    };
    let combined = format!("{}\n{}", out.stdout, out.stderr).to_ascii_lowercase();
    if combined.contains("not logged into antigravity")
        || combined.contains("not logged in")
        || combined.contains("please run `agy login`")
        || combined.contains("authentication required")
    {
        return (Vec::new(), Some(false));
    }
    if out.success {
        let models = parse_antigravity_model_lines(&out.stdout);
        let auth = if !models.is_empty() || !out.stdout.trim().is_empty() {
            Some(true)
        } else {
            None
        };
        return (models, auth);
    }
    (Vec::new(), None)
}

pub fn discover_antigravity_models_sync(binary: &Path) -> Vec<ProviderModelInfo> {
    probe_antigravity_models_and_auth_sync(binary).0
}

fn probe_cli_version_sync(kind: ProviderKind, binary: &Path) -> Option<String> {
    let extra_env: &[(&str, &str)] = if kind == ProviderKind::Antigravity {
        &[("NO_BROWSER", "true"), ("AGY_CLI_DISABLE_AUTO_UPDATE", "true")]
    } else {
        &[]
    };
    let out = run_cli_probe_sync(binary, &["--version"], extra_env, Duration::from_secs(4))?;
    if !out.success {
        return None;
    }
    let text = if out.stdout.trim().is_empty() {
        out.stderr
    } else {
        out.stdout
    };
    let line = strip_ansi(&text).lines().next()?.trim().to_string();
    if line.is_empty() {
        return None;
    }
    for tok in line.split_whitespace() {
        let cleaned = tok.trim_start_matches('v').trim_matches(|c: char| {
            !c.is_ascii_alphanumeric() && c != '.' && c != '-'
        });
        if cleaned.chars().next().is_some_and(|c| c.is_ascii_digit()) && cleaned.contains('.') {
            return Some(cleaned.to_string());
        }
    }
    Some(line.chars().take(48).collect())
}

fn parse_semver_tuple(raw: &str) -> Option<(u32, u32, u32)> {
    let core = raw.split('-').next().unwrap_or(raw);
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn probe_auth_status_fast(
    kind: ProviderKind,
    binary: Option<&Path>,
    home_override: Option<&str>,
) -> (String, Option<String>, Option<String>) {
    let home = resolve_user_home();
    match kind {
        ProviderKind::ClaudeAgent => {
            if std::env::var("ANTHROPIC_API_KEY")
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
            {
                return (
                    "authenticated".to_string(),
                    Some("api-key".to_string()),
                    Some("Anthropic API key".to_string()),
                );
            }
            if std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
            {
                return (
                    "authenticated".to_string(),
                    Some("oauth".to_string()),
                    Some("Claude OAuth token".to_string()),
                );
            }
            let base = home_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(expand_tilde)
                .or_else(|| {
                    std::env::var("CLAUDE_CONFIG_DIR")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| expand_tilde(&s))
                })
                .unwrap_or_else(|| home.join(".claude"));
            for fname in [".credentials.json", "credentials.json"] {
                let p = base.join(fname);
                if let Ok(raw) = std::fs::read_to_string(&p) {
                    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                        let has_token = val
                            .pointer("/claudeAiOauth/accessToken")
                            .or_else(|| val.get("accessToken"))
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty());
                        if has_token {
                            return (
                                "authenticated".to_string(),
                                Some("oauth".to_string()),
                                Some("Claude subscription".to_string()),
                            );
                        }
                    }
                }
            }
            #[cfg(target_os = "macos")]
            {
                return (
                    "authenticated".to_string(),
                    Some("oauth".to_string()),
                    Some("macOS Keychain".to_string()),
                );
            }
            #[cfg(not(target_os = "macos"))]
            {
                // An inherited CLAUDE_CONFIG_DIR reaches the CLI as is. Setting it to the
                // default would move the CLI's `.claude.json` lookup into `~/.claude`.
                let config_dir = home_override
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(expand_tilde);
                let account = binary.and_then(|bin| {
                    probe_claude_account_sync(
                        bin,
                        config_dir.as_deref(),
                        CLAUDE_ACCOUNT_PROBE_TIMEOUT,
                    )
                });
                match account.as_ref().map(claude_auth_status_from_account) {
                    Some(status) => (status.to_string(), None, None),
                    None => ("unknown".to_string(), None, None),
                }
            }
        }
        ProviderKind::Codex => {
            if std::env::var("OPENAI_API_KEY")
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
            {
                return (
                    "authenticated".to_string(),
                    Some("api-key".to_string()),
                    Some("OpenAI API key".to_string()),
                );
            }
            let mut candidate_dirs: Vec<PathBuf> = Vec::new();
            if let Some(h) = home_override.map(str::trim).filter(|s| !s.is_empty()) {
                candidate_dirs.push(expand_tilde(h));
            } else if let Ok(h) = std::env::var("CODEX_HOME") {
                if !h.trim().is_empty() {
                    candidate_dirs.push(expand_tilde(h.trim()));
                }
            }
            candidate_dirs.push(home.join(".codex"));
            if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
                if !xdg.trim().is_empty() {
                    candidate_dirs.push(PathBuf::from(xdg.trim()).join("codex"));
                }
            }
            candidate_dirs.push(home.join(".config").join("codex"));
            for dir in &candidate_dirs {
                let auth_file = dir.join("auth.json");
                if let Ok(raw) = std::fs::read_to_string(&auth_file) {
                    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                        let has_oauth = val
                            .pointer("/tokens/access_token")
                            .or_else(|| val.get("access_token"))
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty());
                        let has_api_key = val
                            .get("OPENAI_API_KEY")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty());
                        if has_oauth {
                            return (
                                "authenticated".to_string(),
                                Some("oauth".to_string()),
                                Some("ChatGPT OAuth".to_string()),
                            );
                        }
                        if has_api_key {
                            return (
                                "authenticated".to_string(),
                                Some("api-key".to_string()),
                                Some("OpenAI API key".to_string()),
                            );
                        }
                    }
                }
            }
            if let Some(bin) = binary {
                let mut extra_env: Vec<(&str, &str)> = Vec::new();
                let owned_home = home_override
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|h| expand_tilde(h).to_string_lossy().to_string());
                if let Some(ref h) = owned_home {
                    extra_env.push(("CODEX_HOME", h.as_str()));
                }
                if let Some(out) = run_cli_probe_sync(
                    bin,
                    &["-c", "mcp_servers={}", "login", "status"],
                    &extra_env,
                    Duration::from_secs(4),
                ) {
                    let combined = format!("{}\n{}", out.stdout, out.stderr).to_ascii_lowercase();
                    if out.success && combined.contains("logged in") && !combined.contains("not logged in") {
                        return ("authenticated".to_string(), Some("oauth".to_string()), None);
                    }
                    if combined.contains("not logged in") || !out.success {
                        return ("unauthenticated".to_string(), None, None);
                    }
                }
            }
            ("unknown".to_string(), None, None)
        }
        ProviderKind::Antigravity => ("unknown".to_string(), None, None),
        ProviderKind::Grok => {
            if std::env::var("XAI_API_KEY")
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
            {
                ("authenticated".to_string(), Some("api-key".to_string()), None)
            } else {
                ("unknown".to_string(), None, None)
            }
        }
        ProviderKind::Droid => {
            if std::env::var("FACTORY_API_KEY")
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
            {
                ("authenticated".to_string(), Some("api-key".to_string()), None)
            } else {
                ("unknown".to_string(), None, None)
            }
        }
        ProviderKind::Devin => {
            if std::env::var("WINDSURF_API_KEY")
                .or_else(|_| std::env::var("DEVIN_API_KEY"))
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
            {
                ("authenticated".to_string(), Some("api-key".to_string()), None)
            } else {
                ("unknown".to_string(), None, None)
            }
        }
        ProviderKind::Cursor | ProviderKind::Opencode | ProviderKind::Pi | ProviderKind::Omp => {
            ("unknown".to_string(), None, None)
        }
    }
}

pub fn default_models_for_provider(kind: ProviderKind) -> Vec<ProviderModelInfo> {
    let m = |slug: &str,
             name: &str,
             efforts: &[&str],
             default_eff: Option<&str>,
             fast: Option<bool>,
             thinking: Option<bool>,
             auto_mode: Option<bool>| ProviderModelInfo {
        slug: slug.to_string(),
        name: name.to_string(),
        supported_reasoning_efforts: make_efforts(efforts),
        default_reasoning_effort: default_eff.map(ToString::to_string),
        supports_fast_mode: fast,
        supports_thinking_toggle: thinking,
        supports_auto_mode: auto_mode,
    };

    match kind {
        // Discovered lazily via app-server model/list.
        ProviderKind::Codex => Vec::new(),
        ProviderKind::ClaudeAgent => vec![
            m("claude-opus-4-6", "Claude Opus 4.6", &["low", "medium", "high", "max", "ultrathink"], Some("high"), Some(false), None, Some(true)),
            m("claude-sonnet-4-6", "Claude Sonnet 4.6", &["low", "medium", "high", "max", "ultrathink"], Some("high"), Some(false), None, Some(true)),
            m("claude-haiku-4-5", "Claude Haiku 4.5", &[], None, Some(false), Some(true), Some(true)),
            m("claude-opus-4-7", "Claude Opus 4.7", &["low", "medium", "high", "xhigh", "max", "ultrathink", "ultracode"], Some("high"), Some(false), None, Some(true)),
            m("claude-opus-4-8", "Claude Opus 4.8", &["low", "medium", "high", "xhigh", "max", "ultrathink", "ultracode"], Some("high"), Some(false), None, Some(true)),
            m("claude-opus-4-5", "Claude Opus 4.5", &["low", "medium", "high"], Some("high"), Some(false), None, Some(true)),
            m("claude-sonnet-5", "Claude Sonnet 5", &["low", "medium", "high", "xhigh", "max", "ultracode"], Some("high"), Some(false), None, Some(true)),
            m("claude-opus-5", "Claude Opus 5", &["low", "medium", "high", "xhigh", "max", "ultracode"], Some("high"), Some(false), None, Some(true)),
            m("claude-opus-5-5", "Claude Opus 5.5", &["low", "medium", "high", "xhigh", "max", "ultracode"], Some("high"), Some(false), None, Some(true)),
            m("claude-fable-5", "Claude Fable 5", &["low", "medium", "high", "xhigh", "max", "ultracode"], Some("high"), Some(false), None, Some(true)),
            m("claude-fable-5-1", "Claude Fable 5.1", &["low", "medium", "high", "xhigh", "max", "ultracode"], Some("high"), Some(false), None, Some(true)),
        ],
        ProviderKind::Cursor => vec![
            m("auto", "Auto", &[], None, None, None, None),
            m("claude-4.6-opus", "Claude 4.6 Opus", &["low", "medium", "high", "xhigh", "max"], Some("high"), Some(true), Some(true), None),
            m("claude-4.6-sonnet", "Claude 4.6 Sonnet", &["low", "medium", "high", "xhigh", "max"], Some("high"), Some(true), Some(true), None),
            m("gpt-5.4", "GPT-5.4", &["low", "medium", "high", "xhigh"], Some("high"), Some(true), None, None),
        ],
        ProviderKind::Devin => vec![
            m("devin-default", "Devin", &["low", "medium", "high"], Some("medium"), None, None, None),
        ],
        ProviderKind::Antigravity => vec![
            m("Gemini 3.1 Pro", "Gemini 3.1 Pro", &["low", "high"], Some("high"), None, None, None),
            m("Gemini 3 Flash", "Gemini 3 Flash", &["minimal", "low", "medium", "high"], Some("medium"), None, None, None),
        ],
        ProviderKind::Grok => vec![
            m("grok-4.6", "Grok 4.6", &["low", "medium", "high", "xhigh"], Some("high"), Some(false), None, None),
            m("grok-code-fast-1", "Grok Code Fast 1", &["low", "medium", "high"], Some("medium"), Some(false), None, None),
        ],
        ProviderKind::Droid => vec![
            m("auto", "Auto Model", &[], None, None, None, None),
            m("claude-opus-4-6", "Claude Opus 4.6", &["off", "low", "medium", "high", "max"], Some("high"), None, None, None),
            m("claude-sonnet-4-6", "Claude Sonnet 4.6", &["off", "low", "medium", "high", "max"], Some("high"), None, None, None),
            m("gpt-5.4", "GPT-5.4", &["low", "medium", "high", "xhigh"], Some("high"), None, None, None),
        ],
        ProviderKind::Opencode => vec![
            m("default", "OpenCode Default", &[], None, None, None, None),
        ],
        ProviderKind::Pi => vec![
            m("openai/gpt-5.5", "OpenAI GPT-5.5", &["off", "minimal", "low", "medium", "high", "xhigh", "max"], Some("medium"), None, None, None),
        ],
        ProviderKind::Omp => vec![
            m("default", "OMP Default", &["off", "auto", "minimal", "low", "medium", "high", "xhigh", "max"], Some("auto"), None, None, None),
        ],
    }
}

fn allowed_providers_from_env() -> Option<HashSet<String>> {
    let raw = std::env::var("SAINT_PROVIDERS").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let set: HashSet<String> = trimmed
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| match s {
            "gemini" => "antigravity".to_string(),
            "kilo" => "opencode".to_string(),
            other => other.to_string(),
        })
        .collect();
    if set.is_empty() { None } else { Some(set) }
}

pub fn default_binary_for_provider(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Codex => "codex",
        ProviderKind::ClaudeAgent => "claude",
        ProviderKind::Cursor => "cursor-agent",
        ProviderKind::Devin => "devin",
        ProviderKind::Antigravity => "agy",
        ProviderKind::Grok => "grok",
        ProviderKind::Droid => "droid",
        ProviderKind::Opencode => "opencode",
        ProviderKind::Pi => "pi",
        ProviderKind::Omp => "omp",
    }
}

pub fn display_name_for_provider(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Codex => "Codex",
        ProviderKind::ClaudeAgent => "Claude Code",
        ProviderKind::Cursor => "Cursor",
        ProviderKind::Devin => "Devin",
        ProviderKind::Antigravity => "Antigravity",
        ProviderKind::Grok => "Grok",
        ProviderKind::Droid => "Droid",
        ProviderKind::Opencode => "OpenCode",
        ProviderKind::Pi => "Pi",
        ProviderKind::Omp => "OMP",
    }
}

fn provider_kind_from_key(key: &str) -> Option<ProviderKind> {
    match key {
        "codex" => Some(ProviderKind::Codex),
        "claudeAgent" => Some(ProviderKind::ClaudeAgent),
        "cursor" => Some(ProviderKind::Cursor),
        "devin" => Some(ProviderKind::Devin),
        "antigravity" | "gemini" => Some(ProviderKind::Antigravity),
        "grok" => Some(ProviderKind::Grok),
        "droid" => Some(ProviderKind::Droid),
        "opencode" | "kilo" => Some(ProviderKind::Opencode),
        "pi" => Some(ProviderKind::Pi),
        "omp" => Some(ProviderKind::Omp),
        _ => None,
    }
}

fn append_custom_models(models: &mut Vec<ProviderModelInfo>, cfg: Option<&Value>) {
    let Some(arr) = cfg.and_then(|v| v.get("customModels")).and_then(Value::as_array) else {
        return;
    };
    let mut existing: HashSet<String> = models.iter().map(|m| m.slug.clone()).collect();
    for item in arr {
        if let Some(slug) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            if existing.insert(slug.to_string()) {
                models.push(ProviderModelInfo {
                    slug: slug.to_string(),
                    name: slug.to_string(),
                    supported_reasoning_efforts: None,
                    default_reasoning_effort: None,
                    supports_fast_mode: None,
                    supports_thinking_toggle: None,
                    supports_auto_mode: None,
                });
            }
        }
    }
}

pub fn all_provider_statuses(
    enabled_map: Option<&serde_json::Map<String, Value>>,
    checked_at: &str,
) -> Vec<ProviderStatusInfo> {
    all_provider_statuses_with_instances(enabled_map, None, checked_at)
}

pub fn all_provider_statuses_with_instances(
    enabled_map: Option<&serde_json::Map<String, Value>>,
    provider_instances: Option<&serde_json::Map<String, Value>>,
    checked_at: &str,
) -> Vec<ProviderStatusInfo> {
    let env_allowlist = allowed_providers_from_env();
    let ordered_kinds = [
        ProviderKind::Codex,
        ProviderKind::ClaudeAgent,
        ProviderKind::Cursor,
        ProviderKind::Devin,
        ProviderKind::Antigravity,
        ProviderKind::Grok,
        ProviderKind::Droid,
        ProviderKind::Opencode,
        ProviderKind::Pi,
        ProviderKind::Omp,
    ];

    // Probes spawn each provider CLI (`--version`, auth, models), so they are
    // collected first and run concurrently below; sequential probing made a
    // cold `server.getConfig` take several seconds.
    let mut jobs: Vec<StatusJob<'_>> = Vec::new();
    let mut seen_instances = HashSet::new();

    for kind in ordered_kinds {
        let key = kind.as_str();
        if let Some(ref allow) = env_allowlist {
            if !allow.contains(key) {
                continue;
            }
        }
        let provider_cfg = enabled_map.and_then(|m| m.get(key));
        let instance_override = provider_instances.and_then(|m| m.get(key));
        let display_name = instance_override
            .and_then(|v| v.get("displayName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| display_name_for_provider(kind));

        jobs.push(StatusJob {
            kind,
            instance_id: key,
            display_name,
            provider_cfg,
            instance_cfg: instance_override,
        });
        seen_instances.insert(key.to_string());
    }

    // Also emit any additional configured provider instances (e.g. secondary Claude/Codex accounts).
    if let Some(instances) = provider_instances {
        let mut keys: Vec<&String> = instances.keys().collect();
        keys.sort();
        for instance_id in keys {
            if seen_instances.contains(instance_id) {
                continue;
            }
            let inst_val = &instances[instance_id];
            let Some(driver_key) = inst_val.get("driver").and_then(Value::as_str) else {
                continue;
            };
            let Some(kind) = provider_kind_from_key(driver_key) else {
                continue;
            };
            if let Some(ref allow) = env_allowlist {
                if !allow.contains(kind.as_str()) {
                    continue;
                }
            }
            let display_name = inst_val
                .get("displayName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(instance_id.as_str());
            let base_cfg = enabled_map.and_then(|m| m.get(kind.as_str()));
            let nested_cfg = inst_val.get("config");
            jobs.push(StatusJob {
                kind,
                instance_id,
                display_name,
                provider_cfg: nested_cfg.or(base_cfg),
                instance_cfg: Some(inst_val),
            });
        }
    }

    std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .iter()
            .map(|job| {
                scope.spawn(move || {
                    build_provider_status(
                        job.kind,
                        job.instance_id,
                        job.display_name,
                        job.provider_cfg,
                        job.instance_cfg,
                        checked_at,
                    )
                })
            })
            .collect();
        // Same panic behavior as the former sequential loop.
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    })
}

struct StatusJob<'a> {
    kind: ProviderKind,
    instance_id: &'a str,
    display_name: &'a str,
    provider_cfg: Option<&'a Value>,
    instance_cfg: Option<&'a Value>,
}

fn build_provider_status(
    kind: ProviderKind,
    instance_id: &str,
    display_name: &str,
    provider_cfg: Option<&Value>,
    instance_cfg: Option<&Value>,
    checked_at: &str,
) -> ProviderStatusInfo {
    let default_bin = default_binary_for_provider(kind);
    let enabled = instance_cfg
        .and_then(|v| v.get("enabled"))
        .and_then(Value::as_bool)
        .or_else(|| {
            provider_cfg
                .and_then(|v| v.get("enabled"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(true);

    let configured_bin = instance_cfg
        .and_then(|v| v.pointer("/config/binaryPath"))
        .and_then(Value::as_str)
        .or_else(|| {
            provider_cfg
                .and_then(|v| v.get("binaryPath"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let home_override = instance_cfg
        .and_then(|v| v.pointer("/config/homePath"))
        .and_then(Value::as_str)
        .or_else(|| {
            provider_cfg
                .and_then(|v| v.get("homePath"))
                .and_then(Value::as_str)
        });

    let effective_bin = configured_bin.unwrap_or(default_bin);
    let resolved_path = resolve_binary_path(effective_bin);
    let installed = resolved_path.is_some();
    let available = enabled && installed;
    // `agy models` is the slowest probe (seconds); overlap it with `--version`.
    let probe_bin = resolved_path.as_deref().filter(|_| available);
    let (version, agy_probe) = std::thread::scope(|scope| {
        let agy = probe_bin
            .filter(|_| kind == ProviderKind::Antigravity)
            .map(|p| scope.spawn(move || probe_antigravity_models_and_auth_sync(p)));
        let version = probe_bin.and_then(|p| probe_cli_version_sync(kind, p));
        let agy = agy.map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)));
        (version, agy)
    });

    let (mut auth_status, auth_type, auth_label) = if available {
        probe_auth_status_fast(kind, resolved_path.as_deref(), home_override)
    } else {
        ("unknown".to_string(), None, None)
    };

    let mut models = if let Some((discovered, agy_auth)) = agy_probe {
        match agy_auth {
            Some(true) => auth_status = "authenticated".to_string(),
            Some(false) => auth_status = "unauthenticated".to_string(),
            None => {}
        }
        if discovered.is_empty() {
            default_models_for_provider(kind)
        } else {
            discovered
        }
    } else {
        default_models_for_provider(kind)
    };
    append_custom_models(&mut models, provider_cfg);
    if let Some(inst_inner) = instance_cfg.and_then(|v| v.get("config")) {
        append_custom_models(&mut models, Some(inst_inner));
    }

    let status = if !enabled {
        "warning".to_string()
    } else if !installed || auth_status == "unauthenticated" {
        "error".to_string()
    } else if kind == ProviderKind::Antigravity && auth_status == "unknown" {
        "warning".to_string()
    } else {
        "ready".to_string()
    };

    let message = if !enabled {
        None
    } else if !installed {
        Some(format!(
            "{display_name} CLI ({effective_bin}) is not installed or not executable."
        ))
    } else if auth_status == "unauthenticated" {
        Some(format!(
            "{display_name} CLI is not signed in. Sign in via `{effective_bin}`."
        ))
    } else {
        None
    };

    let unavailable_reason = if available && auth_status != "unauthenticated" {
        None
    } else if !enabled {
        Some(format!("{display_name} is disabled in Settings."))
    } else {
        message.clone()
    };

    let supports_auto_runtime_mode = if !available {
        None
    } else {
        match kind {
            ProviderKind::ClaudeAgent | ProviderKind::Codex => Some(true),
            ProviderKind::Antigravity => version
                .as_deref()
                .and_then(parse_semver_tuple)
                .map(|v| v >= (1, 5, 4)),
            _ => None,
        }
    };
    let auto_runtime_mode_binary_path = if supports_auto_runtime_mode == Some(true) {
        resolved_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
    } else {
        None
    };

    ProviderStatusInfo {
        provider: kind,
        driver: kind,
        instance_id: instance_id.to_string(),
        display_name: display_name.to_string(),
        name: display_name.to_string(),
        binary: effective_bin.to_string(),
        enabled,
        installed,
        available,
        availability: if available {
            "available".to_string()
        } else {
            "unavailable".to_string()
        },
        unavailable_reason,
        status,
        auth_status,
        auth_type,
        auth_label,
        version,
        supports_auto_runtime_mode,
        auto_runtime_mode_binary_path,
        voice_transcription_available: if kind == ProviderKind::Codex && available {
            Some(true)
        } else {
            None
        },
        checked_at: checked_at.to_string(),
        message,
        models,
    }
}

pub fn default_providers_settings_json() -> Value {
    json!({
        "codex": { "enabled": true, "binaryPath": "codex", "homePath": "", "customModels": [], "accounts": [], "selectedAccountId": "default" },
        "claudeAgent": { "enabled": true, "binaryPath": "claude", "homePath": "", "launchArgs": "", "enableArtifacts": false, "confirmColdCacheResume": false, "customModels": [] },
        "cursor": { "enabled": true, "binaryPath": "cursor-agent", "apiEndpoint": "", "customModels": [] },
        "devin": { "enabled": true, "binaryPath": "devin", "customModels": [] },
        "antigravity": { "enabled": true, "binaryPath": "agy", "customModels": [] },
        "grok": { "enabled": true, "binaryPath": "grok", "customModels": [] },
        "droid": { "enabled": true, "binaryPath": "droid", "customModels": [] },
        "opencode": { "enabled": true, "binaryPath": "opencode", "serverUrl": "", "serverPasswordConfigured": false, "experimentalWebSockets": false, "customModels": [] },
        "pi": { "enabled": true, "binaryPath": "pi", "agentDir": "", "customModels": [] },
        "omp": { "enabled": true, "binaryPath": "omp", "agentDir": "", "customModels": [] }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_prefers_cmd_launcher_over_npm_shell_shim() {
        let dir = std::env::temp_dir().join(format!("saint-resolve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // npm writes both an extensionless sh script and a .cmd launcher.
        std::fs::write(dir.join("fakecli"), "#!/bin/sh\nexec node \"$@\"\n").unwrap();
        std::fs::write(dir.join("fakecli.cmd"), "@echo off\r\n").unwrap();
        let resolved = resolve_binary_path(&dir.join("fakecli").to_string_lossy()).unwrap();
        assert_eq!(resolved, dir.join("fakecli.cmd"));

        // A shim alone is not launchable; a real PE image without an extension is.
        std::fs::remove_file(dir.join("fakecli.cmd")).unwrap();
        assert_eq!(resolve_binary_path(&dir.join("fakecli").to_string_lossy()), None);
        std::fs::write(dir.join("fakecli"), b"MZ\x90\x00").unwrap();
        assert_eq!(
            resolve_binary_path(&dir.join("fakecli").to_string_lossy()),
            Some(dir.join("fakecli"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn antigravity_defaults_to_agy_binary() {
        let statuses = all_provider_statuses(None, "2026-01-01T00:00:00Z");
        let agy = statuses
            .iter()
            .find(|s| s.provider == ProviderKind::Antigravity)
            .expect("antigravity status");
        assert_eq!(agy.binary, "agy");
    }

    #[test]
    fn agy_auto_leaves_effort_to_the_cli() {
        for effort in [None, Some("auto")] {
            assert_eq!(resolve_antigravity_cli_model_label("Gemini Flash", effort), "Gemini Flash");
        }
        assert_eq!(resolve_antigravity_cli_model_label("Gemini Flash", Some("low")), "Gemini Flash (Low)");
    }

    #[test]
    fn parses_agy_models_tab_and_plain_lines() {
        let sample = "\
gemini-3.1-pro-high\tGemini 3.1 Pro (High)
gemini-3.1-pro-low\tGemini 3.1 Pro (Low)
* Gemini 3 Flash (Medium)
* Gemini 3 Flash (High)
Fetching models...
";
        let parsed = parse_antigravity_model_lines(sample);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].slug, "Gemini 3.1 Pro");
        let effs: Vec<&str> = parsed[0]
            .supported_reasoning_efforts
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| e.value.as_str())
            .collect();
        assert_eq!(effs, vec!["low", "high"]);
        assert_eq!(parsed[0].default_reasoning_effort.as_deref(), Some("high"));
    }

    #[test]
    fn respects_configured_binary_path_and_disabled_flag() {
        let mut settings = serde_json::Map::new();
        let current_exe = std::env::current_exe().expect("current exe");
        settings.insert(
            "codex".into(),
            json!({
                "enabled": true,
                "binaryPath": current_exe.to_string_lossy(),
            }),
        );
        settings.insert(
            "claudeAgent".into(),
            json!({
                "enabled": false,
            }),
        );

        let statuses = all_provider_statuses(Some(&settings), "2026-01-01T00:00:00Z");
        let codex = statuses
            .iter()
            .find(|s| s.provider == ProviderKind::Codex)
            .expect("codex");
        assert!(codex.installed);
        assert!(codex.available);
        assert_eq!(codex.status, "ready");
        assert_eq!(codex.message, None);

        let claude = statuses
            .iter()
            .find(|s| s.provider == ProviderKind::ClaudeAgent)
            .expect("claudeAgent");
        assert!(!claude.enabled);
        assert!(!claude.available);
        assert_eq!(claude.message, None);
    }

    #[test]
    fn claude_auth_status_follows_the_session_account() {
        use serde_json::json;
        for (account, expected) in [
            (json!({ "tokenSource": "none", "apiProvider": "firstParty" }), "unauthenticated"),
            (json!({ "tokenSource": "none", "apiKeySource": "none" }), "unauthenticated"),
            (json!({ "tokenSource": "none", "apiKeySource": "ANTHROPIC_API_KEY" }), "authenticated"),
            (json!({ "tokenSource": "none", "apiProvider": "bedrock" }), "authenticated"),
            (json!({ "tokenSource": "none", "subscriptionType": "max" }), "authenticated"),
            (json!({ "apiProvider": "firstParty", "email": "a@b.c" }), "authenticated"),
            (json!({ "tokenSource": "claude.ai" }), "authenticated"),
        ] {
            assert_eq!(claude_auth_status_from_account(&account), expected, "{account}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn claude_account_probe_reads_the_initialize_answer_and_times_out() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("saint-claude-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            path
        };
        // Echoes the config dir it got, so the test sees the override reach the CLI.
        let answer = write(
            "claude-ok",
            r#"#!/bin/sh
read -r _line
echo 'not json'
echo '{"type":"control_response","response":{"subtype":"success","request_id":"other","response":{}}}'
printf '{"type":"control_response","response":{"subtype":"success","request_id":"saint-discovery-initialize","response":{"account":{"tokenSource":"none","dir":"%s"}}}}\n' "$CLAUDE_CONFIG_DIR"
sleep 30
"#,
        );
        let account = probe_claude_account_sync(
            &answer,
            Some(Path::new("/tmp/probe-home")),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(account["tokenSource"], "none");
        assert_eq!(account["dir"], "/tmp/probe-home");
        let silent = write("claude-silent", "#!/bin/sh\nsleep 30\n");
        let started = Instant::now();
        assert!(probe_claude_account_sync(&silent, None, Duration::from_millis(200)).is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
        let error = write(
            "claude-error",
            r#"#!/bin/sh
read -r _line
echo '{"type":"control_response","response":{"subtype":"error","request_id":"saint-discovery-initialize","error":"boom"}}'
"#,
        );
        assert!(probe_claude_account_sync(&error, None, Duration::from_secs(5)).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}