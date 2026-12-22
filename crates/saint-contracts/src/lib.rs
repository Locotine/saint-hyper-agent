//! Shared Rust wire contracts mirroring `packages/contracts`.

pub mod model;
pub mod rpc;

pub use model::{
    DEFAULT_CODEX_MODEL, ModelSelection, ModelSelectionEffortError, ProviderKind, RuntimeMode,
    get_primary_effort_option_key, is_removed_provider_reference, validate_model_selection_effort,
};
pub use rpc::{HealthResponse, RpcErrorPayload, RpcRequestEnvelope, RpcResponseEnvelope};
