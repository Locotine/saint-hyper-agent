//! Codex app-server JSON-RPC framing & adapter skeleton (Phase 5).

use saint_contracts::ProviderKind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
}

impl CodexJsonRpcAdapter {
    pub fn new(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
        }
    }

    pub fn build_turn_start_frame(id: u64, req: &StartTurnRequest) -> JsonRpcRequest {
        let effort = req
            .model_selection
            .options
            .as_ref()
            .and_then(|o| o.get("reasoningEffort"))
            .and_then(Value::as_str);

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
        _request: StartTurnRequest,
        _events_tx: mpsc::Sender<ProviderEvent>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ProviderError>> + Send + '_>>
    {
        Box::pin(async {
            Err(ProviderError::Unsupported(
                "Codex app-server live process supervisor is scheduled for Phase 5.1.".to_string(),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saint_contracts::{ModelSelection, RuntimeMode};
    use serde_json::Map;

    #[test]
    fn builds_codex_turn_start_jsonrpc_frame() {
        let mut opts = Map::new();
        opts.insert("reasoningEffort".to_string(), Value::String("xhigh".to_string()));
        let req = StartTurnRequest {
            thread_id: "t-1".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: "/repo".to_string(),
            prompt: "Run checks".to_string(),
            model_selection: ModelSelection {
                provider: ProviderKind::Codex,
                instance_id: None,
                model: "gpt-5.4".to_string(),
                options: Some(opts),
                supports_auto_mode: None,
            },
            runtime_mode: RuntimeMode::ApprovalRequired,
        };
        let frame = CodexJsonRpcAdapter::build_turn_start_frame(7, &req);
        assert_eq!(frame.jsonrpc, "2.0");
        assert_eq!(frame.id, 7);
        assert_eq!(frame.method, "turn/start");
        assert_eq!(frame.params["model"], "gpt-5.4");
        assert_eq!(frame.params["reasoningEffort"], "xhigh");
    }
}
