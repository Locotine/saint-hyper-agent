//! Generic streaming CLI provider adapter for Saint providers
//! (`antigravity`, `opencode`)
//! plus PATH binary discovery, dynamic model parsing & status reporting for all 4 providers.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;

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

pub fn strip_ansi(input: &str) -> String {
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
        ProviderKind::Antigravity => vec![
            m("Gemini 3.1 Pro", "Gemini 3.1 Pro", &["low", "high"], Some("high"), None, None, None),
            m("Gemini 3 Flash", "Gemini 3 Flash", &["minimal", "low", "medium", "high"], Some("medium"), None, None, None),
        ],
        ProviderKind::Opencode => vec![
            m("default", "OpenCode Default", &[], None, None, None, None),
        ],
    }
}

pub fn allowed_providers_from_env() -> Option<HashSet<String>> {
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
        ProviderKind::Antigravity => "agy",
        ProviderKind::Opencode => "opencode",
    }
}

pub fn display_name_for_provider(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Codex => "Codex",
        ProviderKind::ClaudeAgent => "Claude Code",
        ProviderKind::Antigravity => "Antigravity",
        ProviderKind::Opencode => "OpenCode",
    }
}

pub fn append_custom_models(models: &mut Vec<ProviderModelInfo>, cfg: Option<&Value>) {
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

pub fn default_providers_settings_json() -> Value {
    json!({
        "codex": { "enabled": true, "binaryPath": "codex", "homePath": "", "customModels": [], "accounts": [], "selectedAccountId": "default" },
        "claudeAgent": { "enabled": true, "binaryPath": "claude", "homePath": "", "launchArgs": "", "enableArtifacts": false, "confirmColdCacheResume": false, "customModels": [] },
        "antigravity": { "enabled": true, "binaryPath": "agy", "customModels": [] },
        "opencode": { "enabled": true, "binaryPath": "opencode", "serverUrl": "", "serverPasswordConfigured": false, "selfHostedUrl": "", "selfHostedApiKeyConfigured": false, "experimentalWebSockets": false, "customModels": [] }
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
}
