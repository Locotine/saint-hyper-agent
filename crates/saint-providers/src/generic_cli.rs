//! Generic streaming CLI provider adapter for the remaining 8 Saint providers
//! (`cursor`, `devin`, `antigravity`, `grok`, `droid`, `opencode`, `pi`, `omp`)
//! plus PATH binary discovery & status reporting for all 10 providers.

use std::path::Path;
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

            let mut cmd = Command::new(&self.binary);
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

pub fn find_binary_on_path(binary: &str) -> bool {
    let Ok(path_var) = std::env::var("PATH") else {
        return false;
    };
    #[cfg(windows)]
    let exts = ["", ".exe", ".cmd", ".bat"];
    #[cfg(not(windows))]
    let exts = [""];
    for dir in std::env::split_paths(&path_var) {
        for ext in exts {
            let candidate = dir.join(format!("{binary}{ext}"));
            if candidate.is_file() && is_executable(&candidate) {
                return true;
            }
        }
    }
    false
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
            "antigravity",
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
        .map(|(kind, key, name, bin, models)| {
            let enabled = enabled_map
                .and_then(|m| m.get(*key))
                .and_then(|v| v.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let installed = find_binary_on_path(bin);
            let available = enabled && installed;
            let status = if available { "ready" } else { "warning" }.to_string();
            let auth_status = if available { "authenticated" } else { "unknown" }.to_string();
            let message = if !installed {
                Some(format!("{name} CLI ({bin}) is not installed or not executable."))
            } else {
                None
            };
            ProviderStatusInfo {
                provider: *kind,
                driver: *kind,
                instance_id: (*key).to_string(),
                display_name: (*name).to_string(),
                name: (*name).to_string(),
                binary: (*bin).to_string(),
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
