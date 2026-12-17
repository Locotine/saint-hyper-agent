//! Shared Rust wire contracts mirroring `packages/contracts`.

pub mod model;
pub mod rpc;

pub use model::{
    ModelSelection, ModelSelectionEffortError, ProviderKind, RuntimeMode,
    get_primary_effort_option_key, validate_model_selection_effort,
};
pub use rpc::{HealthResponse, RpcErrorPayload, RpcRequestEnvelope, RpcResponseEnvelope};
