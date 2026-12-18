//! Generic streaming CLI provider adapter for the remaining 8 Saint providers
//! (`cursor`, `devin`, `antigravity`, `grok`, `droid`, `opencode`, `pi`, `omp`)
//! plus PATH binary discovery & status reporting for all 10 providers.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::future::Future;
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
pub struct ProviderModelInfo {
    pub slug: String,
    pub name: String,
    pub reasoning_effort_levels: Vec<String>,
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
    pub status: String,
    pub auth_status: String,
    pub checked_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub models: Vec<ProviderModelInfo>,
}

pub struct GenericCliAdapter {
    kind: ProviderKind,
    binary: String,
    display_name: String,
}

impl GenericCliAdapter {
    pub fn new(kind: ProviderKind, binary: impl Into<String>, display_name: impl Into<String>) -> Self {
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
                let msg = format!("{} exited with status {:?}", self.display_name, status.code());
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

fn expand_tilde(raw: &str) -> PathBuf {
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
        dirs.push(home_path.join(".cargo/bin"));
        dirs.push(home_path.join(".bun/bin"));
        dirs.push(home_path.join(".npm-global/bin"));
    }
    #[cfg(unix)]
    {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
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

pub fn all_provider_statuses(
    enabled_map: Option<&serde_json::Map<String, Value>>,
    checked_at: &str,
) -> Vec<ProviderStatusInfo> {
    type ModelDef = (&'static str, &'static str, &'static [&'static str]);
    type ProviderDef = (ProviderKind, &'static str, &'static str, &'static str, &'static [ModelDef]);
    let defs: &[ProviderDef] = &[
        (
            ProviderKind::Codex,
            "codex",
            "Codex",
            "codex",
            &[
                ("gpt-5.4", "GPT-5.4", &["low", "medium", "high"]),
                ("gpt-5.4-mini", "GPT-5.4 Mini", &["low", "medium", "high"]),
            ],
        ),
        (
            ProviderKind::ClaudeAgent,
            "claudeAgent",
            "Claude Code",
            "claude",
            &[
                ("claude-sonnet-4-6", "Claude Sonnet 4.6", &["auto", "low", "medium", "high"]),
                ("claude-opus-4-8", "Claude Opus 4.8", &["auto", "low", "medium", "high"]),
            ],
        ),
        (
            ProviderKind::Cursor,
            "cursor",
            "Cursor",
            "cursor-agent",
            &[("auto", "Cursor Auto", &["low", "medium", "high"])],
        ),
        (
            ProviderKind::Devin,
            "devin",
            "Devin",
            "devin",
            &[("devin-default", "Devin", &["low", "medium", "high"])],
        ),
        (
            ProviderKind::Antigravity,
            "antigravity",
            "Antigravity",
            "agy",
            &[("gemini-4-neon", "Gemini 4 Neon", &["low", "medium", "high"])],
        ),
        (
            ProviderKind::Grok,
            "grok",
            "Grok",
            "grok",
            &[("grok-code-fast-1", "Grok Code Fast 1", &["low", "medium", "high"])],
        ),
        (
            ProviderKind::Droid,
            "droid",
            "Droid",
            "droid",
            &[("droid-default", "Droid", &["low", "medium", "high"])],
        ),
        (
            ProviderKind::Opencode,
            "opencode",
            "OpenCode",
            "opencode",
            &[("default", "OpenCode Default", &[])],
        ),
        (
            ProviderKind::Pi,
            "pi",
            "Pi",
            "pi",
            &[("pi-default", "Pi", &["low", "medium", "high"])],
        ),
        (
            ProviderKind::Omp,
            "omp",
            "OMP",
            "omp",
            &[("omp-default", "OMP", &["auto", "low", "medium", "high"])],
        ),
    ];

    defs.iter()
        .map(|(kind, key, name, default_bin, models)| {
            let provider_cfg = enabled_map.and_then(|m| m.get(*key));
            let enabled = provider_cfg
                .and_then(|v| v.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let configured_bin = provider_cfg
                .and_then(|v| v.get("binaryPath"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let effective_bin = configured_bin.unwrap_or(*default_bin);
            let installed = find_binary_on_path(effective_bin)
                || (configured_bin.is_none()
                    && *kind == ProviderKind::Antigravity
                    && find_binary_on_path("antigravity"));
            let available = enabled && installed;
            let status = if available { "ready" } else { "warning" }.to_string();
            let auth_status = if available { "authenticated" } else { "unknown" }.to_string();
            let message = if !enabled {
                None
            } else if !installed {
                Some(format!(
                    "{name} CLI ({effective_bin}) is not installed or not executable."
                ))
            } else {
                None
            };
            ProviderStatusInfo {
                provider: *kind,
                driver: *kind,
                instance_id: (*key).to_string(),
                display_name: (*name).to_string(),
                name: (*name).to_string(),
                binary: effective_bin.to_string(),
                enabled,
                installed,
                available,
                status,
                auth_status,
                checked_at: checked_at.to_string(),
                message,
                models: models
                    .iter()
                    .map(|(slug, mname, levels)| ProviderModelInfo {
                        slug: (*slug).to_string(),
                        name: (*mname).to_string(),
                        reasoning_effort_levels: levels.iter().map(|s| (*s).to_string()).collect(),
                    })
                    .collect(),
            }
        })
        .collect()
}

pub fn default_providers_settings_json() -> Value {
    json!({
        "codex": { "enabled": true },
        "claudeAgent": { "enabled": true },
        "cursor": { "enabled": true },
        "devin": { "enabled": true },
        "antigravity": { "enabled": true },
        "grok": { "enabled": true },
        "droid": { "enabled": true },
        "opencode": { "enabled": true },
        "pi": { "enabled": true },
        "omp": { "enabled": true }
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
        assert_eq!(codex.auth_status, "authenticated");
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
