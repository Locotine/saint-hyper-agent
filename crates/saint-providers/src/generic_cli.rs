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
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_auto_runtime_mode: Option<bool>,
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
    let chosen = normalized_eff.unwrap_or_else(|| {
        if trimmed.to_ascii_lowercase().contains("carbon")
            || trimmed.to_ascii_lowercase().contains("flash")
        {
            "medium".to_string()
        } else {
            "high".to_string()
        }
    });
    let label = match chosen.as_str() {
        "none" => "None",
        "minimal" => "Minimal",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "XHigh",
        "max" => "Max",
        _ => "High",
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
                .map(ToString::to_string);

            let executable = resolve_binary_path(&self.binary)
                .unwrap_or_else(|| PathBuf::from(&self.binary));
            let mut cmd = Command::new(&executable);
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

            let mut child = cmd.spawn().map_err(|err| {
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

pub fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn fallback_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        let home_path = PathBuf::from(home);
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
    #[cfg(windows)]
    let exts = ["", ".exe", ".cmd", ".bat"];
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
        path.exists()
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

pub fn discover_antigravity_models_sync(binary: &Path) -> Vec<ProviderModelInfo> {
    let Ok(mut child) = std::process::Command::new(binary)
        .arg("models")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };

    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return Vec::new();
                }
                let mut stdout = String::new();
                if let Some(mut out) = child.stdout.take() {
                    use std::io::Read;
                    let _ = out.read_to_string(&mut stdout);
                }
                return parse_antigravity_model_lines(&stdout);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Vec::new();
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => return Vec::new(),
        }
    }
}

fn probe_cli_version_sync(binary: &Path) -> Option<String> {
    let Ok(mut child) = std::process::Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return None;
    };

    let deadline = Instant::now() + Duration::from_millis(1200);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut out = String::new();
                if let Some(mut s) = child.stdout.take() {
                    use std::io::Read;
                    let _ = s.read_to_string(&mut out);
                }
                if out.trim().is_empty() {
                    if let Some(mut s) = child.stderr.take() {
                        use std::io::Read;
                        let _ = s.read_to_string(&mut out);
                    }
                }
                let line = strip_ansi(&out).lines().next()?.trim().to_string();
                if line.is_empty() {
                    return None;
                }
                // Extract semver-like token if present, otherwise first line truncated.
                for tok in line.split_whitespace() {
                    let cleaned = tok.trim_start_matches('v').trim_matches(|c: char| {
                        !c.is_ascii_alphanumeric() && c != '.' && c != '-'
                    });
                    if cleaned.chars().next().is_some_and(|c| c.is_ascii_digit())
                        && cleaned.contains('.')
                    {
                        return Some(cleaned.to_string());
                    }
                }
                return Some(line.chars().take(48).collect());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => return None,
        }
    }
}

fn probe_auth_status_fast(kind: ProviderKind, home_override: Option<&str>) -> String {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    match kind {
        ProviderKind::ClaudeAgent => {
            if std::env::var("ANTHROPIC_API_KEY")
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
                || std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty())
            {
                return "authenticated".to_string();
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
            if base.join(".credentials.json").is_file()
                || base.join("credentials.json").is_file()
                || home.join(".claude.json").is_file()
            {
                return "authenticated".to_string();
            }
            #[cfg(target_os = "macos")]
            {
                // On macOS Claude Code stores OAuth credentials in Keychain (`Claude Code-credentials`),
                // so report authenticated rather than falsely flagging as unauthenticated.
                return "authenticated".to_string();
            }
            #[cfg(not(target_os = "macos"))]
            "unknown".to_string()
        }
        ProviderKind::Codex => {
            if std::env::var("OPENAI_API_KEY")
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
            {
                return "authenticated".to_string();
            }
            let base = home_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(expand_tilde)
                .or_else(|| {
                    std::env::var("CODEX_HOME")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| expand_tilde(&s))
                })
                .unwrap_or_else(|| home.join(".codex"));
            if base.join("auth.json").is_file() {
                "authenticated".to_string()
            } else {
                #[cfg(target_os = "macos")]
                {
                    "authenticated".to_string()
                }
                #[cfg(not(target_os = "macos"))]
                "unknown".to_string()
            }
        }
        ProviderKind::Antigravity => {
            // `agy` may store credentials inside OS keyring or local `~/.gemini/antigravity-cli`;
            // when installed, mark authenticated so the user is never blocked from chatting.
            "authenticated".to_string()
        }
        _ => "authenticated".to_string(),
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
        ProviderKind::Codex => vec![
            m("gpt-6-astra", "GPT-6 Astra", &["low", "medium", "high", "xhigh", "max", "ultra"], Some("medium"), Some(true), None, None),
            m("gpt-6-sol", "GPT-6 Sol", &["low", "medium", "high", "xhigh", "max", "ultra"], Some("medium"), Some(true), None, None),
            m("gpt-6-luna", "GPT-6 Luna", &["low", "medium", "high", "xhigh", "max"], Some("medium"), Some(true), None, None),
            m("gpt-5.5", "GPT-5.5", &["low", "medium", "high", "xhigh"], Some("medium"), Some(true), None, None),
            m("gpt-5.4", "GPT-5.4", &["low", "medium", "high", "xhigh"], Some("high"), Some(true), None, None),
            m("gpt-5.4-mini", "GPT-5.4 Mini", &["low", "medium", "high", "xhigh"], Some("high"), Some(true), None, None),
            m("gpt-5.3-codex", "GPT-5.3 Codex", &["low", "medium", "high", "xhigh"], Some("high"), Some(true), None, None),
            m("gpt-5.3-codex-spark", "GPT-5.3 Codex Spark", &["low", "medium", "high", "xhigh"], Some("high"), Some(true), None, None),
            m("gpt-5.2-codex", "GPT-5.2 Codex", &["low", "medium", "high", "xhigh"], Some("high"), Some(true), None, None),
            m("gpt-5.2", "GPT-5.2", &["low", "medium", "high", "xhigh"], Some("high"), Some(true), None, None),
        ],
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

    let mut statuses = Vec::new();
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

        statuses.push(build_provider_status(
            kind,
            key,
            display_name,
            provider_cfg,
            instance_override,
            checked_at,
        ));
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
            statuses.push(build_provider_status(
                kind,
                instance_id,
                display_name,
                nested_cfg.or(base_cfg),
                Some(inst_val),
                checked_at,
            ));
        }
    }

    statuses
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
    let resolved_path = resolve_binary_path(effective_bin).or_else(|| {
        if configured_bin.is_none() && kind == ProviderKind::Antigravity {
            resolve_binary_path("antigravity")
        } else {
            None
        }
    });
    let installed = resolved_path.is_some();
    let available = enabled && installed;
    let status = if available { "ready" } else { "warning" }.to_string();
    let auth_status = if available {
        probe_auth_status_fast(kind, home_override)
    } else {
        "unknown".to_string()
    };
    let version = if available {
        resolved_path.as_deref().and_then(probe_cli_version_sync)
    } else {
        None
    };
    let message = if !enabled {
        None
    } else if !installed {
        Some(format!(
            "{display_name} CLI ({effective_bin}) is not installed or not executable."
        ))
    } else {
        None
    };

    let mut models = if kind == ProviderKind::Antigravity && available {
        let discovered = resolved_path
            .as_deref()
            .map(discover_antigravity_models_sync)
            .unwrap_or_default();
        if discovered.is_empty() {
            default_models_for_provider(kind)
        } else {
            discovered
        }
    } else {
        default_models_for_provider(kind)
    };
    append_custom_models(&mut models, provider_cfg);

    let unavailable_reason = if available {
        None
    } else if !enabled {
        Some(format!("{display_name} is disabled in Settings."))
    } else {
        message.clone()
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
        version,
        supports_auto_runtime_mode: if kind == ProviderKind::ClaudeAgent && available {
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
}
