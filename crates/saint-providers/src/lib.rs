//! Provider adapter trait and native Rust provider implementations (Phase 5).

pub mod claude;
pub mod claude_discovery;
pub mod host_memory;
pub mod codex;
pub mod generic_cli;
pub mod process_tree;
pub mod skills_catalog;

use std::collections::HashMap;
use std::sync::Arc;

use saint_contracts::{ModelSelection, ProviderKind, RuntimeMode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::mpsc;

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("provider process failed: {0}")]
    Process(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("unsupported operation: {0}")]
    Unsupported(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredModel {
    pub slug: String,
    pub name: String,
    pub reasoning_effort_levels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartTurnRequest {
    pub thread_id: String,
    pub turn_id: String,
    pub cwd: String,
    pub prompt: String,
    pub model_selection: ModelSelection,
    pub runtime_mode: RuntimeMode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ProviderEvent {
    TextDelta {
        turn_id: String,
        delta: String,
    },
    ToolCall {
        turn_id: String,
        name: String,
        arguments: Value,
    },
    TurnCompleted {
        turn_id: String,
    },
    TurnFailed {
        turn_id: String,
        message: String,
    },
}

/// Unified asynchronous interface implemented by every native Rust provider adapter.
pub trait ProviderAdapter: Send + Sync {
    fn kind(&self) -> ProviderKind;
    fn binary_name(&self) -> &str;
    fn start_turn(
        &self,
        request: StartTurnRequest,
        events_tx: mpsc::Sender<ProviderEvent>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ProviderError>> + Send + '_>>;
}

/// Registry holding native Rust provider adapters indexed by `ProviderKind`.
#[derive(Default)]
pub struct ProviderRegistry {
    adapters: HashMap<ProviderKind, Arc<dyn ProviderAdapter>>,
}

impl ProviderRegistry {
    pub fn with_defaults() -> Self {
        let mut reg = Self::default();
        reg.register(Arc::new(codex::CodexJsonRpcAdapter::default()));
        reg.register(Arc::new(claude::ClaudeCliAdapter::default()));
        reg.register(Arc::new(generic_cli::GenericCliAdapter::new(
            ProviderKind::Cursor,
            "cursor-agent",
            "Cursor",
        )));
        reg.register(Arc::new(generic_cli::GenericCliAdapter::new(
            ProviderKind::Devin,
            "devin",
            "Devin",
        )));
        reg.register(Arc::new(generic_cli::GenericCliAdapter::new(
            ProviderKind::Antigravity,
            "agy",
            "Antigravity",
        )));
        reg.register(Arc::new(generic_cli::GenericCliAdapter::new(
            ProviderKind::Grok,
            "grok",
            "Grok",
        )));
        reg.register(Arc::new(generic_cli::GenericCliAdapter::new(
            ProviderKind::Droid,
            "droid",
            "Droid",
        )));
        reg.register(Arc::new(generic_cli::GenericCliAdapter::new(
            ProviderKind::Opencode,
            "opencode",
            "OpenCode",
        )));
        reg.register(Arc::new(generic_cli::GenericCliAdapter::new(
            ProviderKind::Pi,
            "pi",
            "Pi",
        )));
        reg.register(Arc::new(generic_cli::GenericCliAdapter::new(
            ProviderKind::Omp,
            "omp",
            "OMP",
        )));
        reg
    }

    pub fn register(&mut self, adapter: Arc<dyn ProviderAdapter>) {
        self.adapters.insert(adapter.kind(), adapter);
    }

    pub fn get(&self, kind: ProviderKind) -> Option<Arc<dyn ProviderAdapter>> {
        self.adapters.get(&kind).cloned()
    }
}
