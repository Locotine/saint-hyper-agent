//! Codex app-server JSON-RPC framing & live stdio supervisor (Phase 5.1).

use std::process::Stdio;

use saint_contracts::ProviderKind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::{ProviderAdapter, ProviderError, ProviderEvent, StartTurnRequest};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: u64,
    pub method: String,
    pub params: Value,
}

pub struct CodexJsonRpcAdapter {
    binary: String,
    extra_args: Vec<String>,
}

impl CodexJsonRpcAdapter {
    pub fn new(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            extra_args: vec!["app-server".to_string()],
        }
    }

    pub fn with_args(binary: impl Into<String>, extra_args: Vec<String>) -> Self {
        Self {
            binary: binary.into(),
            extra_args,
        }
    }

    pub fn build_turn_start_frame(id: u64, req: &StartTurnRequest) -> JsonRpcRequest {
        let effort = req
            .model_selection
            .options
            .as_ref()
            .and_then(|o| o.get("reasoningEffort"))
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty() && *e != "auto");

        JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id,
            method: "turn/start".to_string(),
            params: json!({
                "threadId": req.thread_id,
                "turnId": req.turn_id,
                "cwd": req.cwd,
                "model": req.model_selection.model,
                "reasoningEffort": effort,
                "input": [{ "type": "text", "text": req.prompt }],
            }),
        }
    }
}

impl Default for CodexJsonRpcAdapter {
    fn default() -> Self {
        Self::new("codex")
    }
}

impl ProviderAdapter for CodexJsonRpcAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Codex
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
        let extra_args = self.extra_args.clone();
        Box::pin(async move {
            let mut cmd = Command::new(&binary);
            cmd.args(&extra_args)
                .current_dir(&request.cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            // Stop the whole tree (npm shim -> node) with the child, not just the shim.
            let (mut child, _tree) = crate::process_tree::spawn(&mut cmd)
                .map_err(|err| ProviderError::Process(format!("Failed to spawn {binary}: {err}")))?;

            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| ProviderError::Process("Missing child stdin pipe".to_string()))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| ProviderError::Process("Missing child stdout pipe".to_string()))?;

            let frame = Self::build_turn_start_frame(1, &request);
            let mut encoded = serde_json::to_string(&frame)
                .map_err(|err| ProviderError::Protocol(err.to_string()))?;
            encoded.push('\n');
            stdin
                .write_all(encoded.as_bytes())
                .await
                .map_err(|err| ProviderError::Process(format!("Failed to write frame: {err}")))?;
            stdin
                .flush()
                .await
                .map_err(|err| ProviderError::Process(format!("Failed to flush stdin: {err}")))?;
            drop(stdin);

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
                if let Some(err) = value.get("error") {
                    let message = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Unknown JSON-RPC error")
                        .to_string();
                    let _ = events_tx
                        .send(ProviderEvent::TurnFailed {
                            turn_id: request.turn_id.clone(),
                            message,
                        })
                        .await;
                    completed = true;
                    break;
                }
                match value.get("method").and_then(Value::as_str) {
                    Some("item/agentMessage/delta") => {
                        if let Some(delta) = value
                            .get("params")
                            .and_then(|p| p.get("delta"))
                            .and_then(Value::as_str)
                        {
                            let _ = events_tx
                                .send(ProviderEvent::TextDelta {
                                    turn_id: request.turn_id.clone(),
                                    delta: delta.to_string(),
                                })
                                .await;
                        }
                    }
                    Some("turn/completed") => {
                        let _ = events_tx
                            .send(ProviderEvent::TurnCompleted {
                                turn_id: request.turn_id.clone(),
                            })
                            .await;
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

    fn sample_request(cwd: String) -> StartTurnRequest {
        let mut opts = Map::new();
        opts.insert("reasoningEffort".to_string(), Value::String("xhigh".to_string()));
        StartTurnRequest {
            thread_id: "t-1".to_string(),
            turn_id: "turn-1".to_string(),
            cwd,
            prompt: "Run checks".to_string(),
            model_selection: ModelSelection {
                provider: ProviderKind::Codex,
                instance_id: None,
                model: "gpt-5.4".to_string(),
                options: Some(opts),
                supports_auto_mode: None,
            },
            runtime_mode: RuntimeMode::ApprovalRequired,
        }
    }

    #[test]
    fn builds_codex_turn_start_jsonrpc_frame() {
        let req = sample_request("/repo".to_string());
        let frame = CodexJsonRpcAdapter::build_turn_start_frame(7, &req);
        assert_eq!(frame.jsonrpc, "2.0");
        assert_eq!(frame.id, 7);
        assert_eq!(frame.method, "turn/start");
        assert_eq!(frame.params["model"], "gpt-5.4");
        assert_eq!(frame.params["reasoningEffort"], "xhigh");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn streams_events_from_live_stdio_jsonrpc_process() {
        let script = r#"read line; echo '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"hello "}}'; echo '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"rust"}}'; echo '{"jsonrpc":"2.0","method":"turn/completed","params":{}}'"#;
        let adapter = CodexJsonRpcAdapter::with_args(
            "sh",
            vec!["-c".to_string(), script.to_string()],
        );
        let (tx, mut rx) = mpsc::channel(8);
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        adapter
            .start_turn(sample_request(cwd), tx)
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
                    turn_id: "turn-1".to_string(),
                    delta: "hello ".to_string(),
                },
                ProviderEvent::TextDelta {
                    turn_id: "turn-1".to_string(),
                    delta: "rust".to_string(),
                },
                ProviderEvent::TurnCompleted {
                    turn_id: "turn-1".to_string(),
                },
            ]
        );
    }
}
