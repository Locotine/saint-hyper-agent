//! Claude CLI stream-json adapter (Phase 5.2).

use std::process::Stdio;

use saint_contracts::ProviderKind;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::{ProviderAdapter, ProviderError, ProviderEvent, StartTurnRequest};

pub struct ClaudeCliAdapter {
    binary: String,
    custom_args: Option<Vec<String>>,
}

impl ClaudeCliAdapter {
    pub fn new(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            custom_args: None,
        }
    }

    pub fn with_args(binary: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            binary: binary.into(),
            custom_args: Some(args),
        }
    }

    pub fn build_cli_args(req: &StartTurnRequest) -> Vec<String> {
        let mut args = vec![
            "-p".to_string(),
            req.prompt.clone(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
            "--model".to_string(),
            req.model_selection.model.clone(),
        ];
        if let Some(effort) = req
            .model_selection
            .options
            .as_ref()
            .and_then(|o| o.get("effort"))
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty() && *e != "auto")
        {
            args.push("--effort".to_string());
            args.push(effort.to_string());
        }
        args
    }
}

impl Default for ClaudeCliAdapter {
    fn default() -> Self {
        Self::new("claude")
    }
}

impl ProviderAdapter for ClaudeCliAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::ClaudeAgent
    }

    fn binary_name(&self) -> &str {
        &self.binary
    }

    fn start_turn(
        &self,
        request: StartTurnRequest,
        events_tx: mpsc::Sender<ProviderEvent>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ProviderError>> + Send + '_>>
    {
        let binary = self.binary.clone();
        let args = self
            .custom_args
            .clone()
            .unwrap_or_else(|| Self::build_cli_args(&request));

        Box::pin(async move {
            let mut cmd = Command::new(&binary);
            cmd.args(&args)
                .current_dir(&request.cwd)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            // Stop the whole tree (npm shim -> node) with the child, not just the shim.
            let (mut child, _tree) = crate::process_tree::spawn(&mut cmd)
                .map_err(|err| ProviderError::Process(format!("Failed to spawn {binary}: {err}")))?;

            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| ProviderError::Process("Missing child stdout pipe".to_string()))?;

            let mut lines = BufReader::new(stdout).lines();
            let mut completed = false;
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                match value.get("type").and_then(Value::as_str) {
                    Some("assistant") => {
                        if let Some(blocks) = value
                            .get("message")
                            .and_then(|m| m.get("content"))
                            .and_then(Value::as_array)
                        {
                            for block in blocks {
                                if block.get("type").and_then(Value::as_str) == Some("text") {
                                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                                        let _ = events_tx
                                            .send(ProviderEvent::TextDelta {
                                                turn_id: request.turn_id.clone(),
                                                delta: text.to_string(),
                                            })
                                            .await;
                                    }
                                }
                            }
                        }
                    }
                    Some("result") => {
                        let is_error = value
                            .get("is_error")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if is_error {
                            let message = value
                                .get("result")
                                .and_then(Value::as_str)
                                .unwrap_or("Claude turn failed")
                                .to_string();
                            let _ = events_tx
                                .send(ProviderEvent::TurnFailed {
                                    turn_id: request.turn_id.clone(),
                                    message,
                                })
                                .await;
                        } else {
                            let _ = events_tx
                                .send(ProviderEvent::TurnCompleted {
                                    turn_id: request.turn_id.clone(),
                                })
                                .await;
                        }
                        completed = true;
                        break;
                    }
                    _ => {}
                }
            }

            let status = child
                .wait()
                .await
                .map_err(|err| ProviderError::Process(format!("Failed waiting for child: {err}")))?;
            if !completed {
                if status.success() {
                    let _ = events_tx
                        .send(ProviderEvent::TurnCompleted {
                            turn_id: request.turn_id,
                        })
                        .await;
                } else {
                    let _ = events_tx
                        .send(ProviderEvent::TurnFailed {
                            turn_id: request.turn_id,
                            message: format!("{binary} exited with status {status}"),
                        })
                        .await;
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saint_contracts::{ModelSelection, RuntimeMode};
    use serde_json::Map;

    fn sample_request(cwd: String, effort: &str) -> StartTurnRequest {
        let mut opts = Map::new();
        opts.insert("effort".to_string(), Value::String(effort.to_string()));
        StartTurnRequest {
            thread_id: "t-claude".to_string(),
            turn_id: "turn-c1".to_string(),
            cwd,
            prompt: "Explain Rust".to_string(),
            model_selection: ModelSelection {
                provider: ProviderKind::ClaudeAgent,
                instance_id: None,
                model: "claude-opus-4-8".to_string(),
                options: Some(opts),
                supports_auto_mode: Some(true),
            },
            runtime_mode: RuntimeMode::Auto,
        }
    }

    #[test]
    fn builds_claude_cli_args_with_and_without_auto_effort() {
        let high = ClaudeCliAdapter::build_cli_args(&sample_request("/repo".to_string(), "high"));
        assert!(high.contains(&"--effort".to_string()));
        assert!(high.contains(&"high".to_string()));

        let auto = ClaudeCliAdapter::build_cli_args(&sample_request("/repo".to_string(), "auto"));
        assert!(!auto.contains(&"--effort".to_string()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn streams_claude_ndjson_events() {
        let script = r#"echo '{"type":"assistant","message":{"content":[{"type":"text","text":"hi claude"}]}}'; echo '{"type":"result","is_error":false}'"#;
        let adapter =
            ClaudeCliAdapter::with_args("sh", vec!["-c".to_string(), script.to_string()]);
        let (tx, mut rx) = mpsc::channel(8);
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        adapter
            .start_turn(sample_request(cwd, "medium"), tx)
            .await
            .expect("start_turn");

        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        assert_eq!(
            events,
            vec![
                ProviderEvent::TextDelta {
                    turn_id: "turn-c1".to_string(),
                    delta: "hi claude".to_string(),
                },
                ProviderEvent::TurnCompleted {
                    turn_id: "turn-c1".to_string(),
                },
            ]
        );
    }
}
