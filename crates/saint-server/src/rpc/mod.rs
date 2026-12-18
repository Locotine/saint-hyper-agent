//! Native WS RPC dispatcher covering all Saint RPC domains.

pub mod editor;
pub mod editor_debug;
pub mod features;
pub mod orchestration;
pub mod projects_and_git;
pub mod server_and_provider;

use std::sync::Arc;

use saint_contracts::{ModelSelection, ProviderKind, validate_model_selection_effort};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};

use crate::{
    AppState,
    rpc_ws::{RpcError, RpcOutcome, encode_chunk},
};

pub fn validate_effort_value(val: &Value, context: &str) -> Result<(), RpcError> {
    let selection: ModelSelection = serde_json::from_value(val.clone())
        .map_err(|_| RpcError::new(format!("{context}: Select a valid model and reasoning effort.")))?;
    let requires_effort = selection.provider != ProviderKind::Opencode;
    validate_model_selection_effort(&selection, requires_effort, Some(context))
        .map_err(|e| RpcError::new(e.to_string()))
}

pub fn spawn_broadcast_stream<T: serde::Serialize + Clone + Send + 'static>(
    mut rx: broadcast::Receiver<T>,
    request_id: String,
    out_tx: mpsc::Sender<String>,
) -> RpcOutcome {
    let handle = tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(item) => {
                    if let Ok(val) = serde_json::to_value(item) {
                        if out_tx.send(encode_chunk(&request_id, val)).await.is_err() {
                            break;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    RpcOutcome::Stream(handle)
}

pub fn spawn_snapshot_broadcast_stream<T: serde::Serialize + Clone + Send + 'static>(
    initial: Value,
    mut rx: broadcast::Receiver<T>,
    request_id: String,
    out_tx: mpsc::Sender<String>,
) -> RpcOutcome {
    let handle = tokio::spawn(async move {
        if out_tx.send(encode_chunk(&request_id, initial)).await.is_err() {
            return;
        }
        loop {
            match rx.recv().await {
                Ok(item) => {
                    if let Ok(val) = serde_json::to_value(item) {
                        if out_tx.send(encode_chunk(&request_id, val)).await.is_err() {
                            break;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    RpcOutcome::Stream(handle)
}

pub async fn dispatch(
    state: Arc<AppState>,
    method: String,
    payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
) -> RpcOutcome {
    if method.starts_with("orchestration.") {
        return orchestration::handle(state, &method, payload, request_id, out_tx).await;
    }
    match method.as_str() {
        "projects.subscribeDevServerEvents" => {
            let servers = projects_and_git::list_dev_servers_values(&state, None).await;
            let initial = serde_json::json!({
                "type": "snapshot",
                "servers": servers,
            });
            return spawn_snapshot_broadcast_stream(
                initial,
                state.events.dev_servers.subscribe(),
                request_id,
                out_tx,
            );
        }
        "projects.subscribeFileChange" => {
            return spawn_broadcast_stream(
                state.events.file_changes.subscribe(),
                request_id,
                out_tx,
            );
        }
        "projects.subscribeWorkspaceChange" => {
            return spawn_broadcast_stream(
                state.events.workspace_changes.subscribe(),
                request_id,
                out_tx,
            );
        }
        "gitLabAuth.subscribeEvents" => {
            return spawn_broadcast_stream(state.events.gitlab_auth.subscribe(), request_id, out_tx);
        }
        "device.subscribeEvents" => {
            return spawn_broadcast_stream(state.events.device.subscribe(), request_id, out_tx);
        }
        "computer.subscribeEvents" => {
            return spawn_broadcast_stream(state.events.computer.subscribe(), request_id, out_tx);
        }
        _ => {}
    }
    if method.starts_with("projects.")
        || method.starts_with("project.")
        || method.starts_with("git.")
        || method.starts_with("gitLabAuth.")
        || method.starts_with("githubInbox.")
        || method.starts_with("pullRequests.")
        || method == "filesystem.browse"
        || method == "shell.openInEditor"
    {
        return RpcOutcome::Unary(projects_and_git::handle(state, &method, payload).await);
    }
    if method.starts_with("terminal.")
        || method.starts_with("todo.")
        || method.starts_with("automation.")
        || method.starts_with("flow.")
        || method.starts_with("ledger.")
        || method.starts_with("sap.")
        || method.starts_with("cyberSecurity.")
        || method.starts_with("projectAgent.")
    {
        return features::handle(state, &method, payload, request_id, out_tx).await;
    }
    server_and_provider::handle(state, &method, payload, request_id, out_tx).await
}
