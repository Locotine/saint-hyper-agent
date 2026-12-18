//! Native WS RPC dispatcher covering all Saint RPC domains.

pub mod editor;
pub mod editor_debug;
pub mod features;
pub mod orchestration;
pub mod projects_and_git;
pub mod server_and_provider;

use std::sync::Arc;

use saint_contracts::{ModelSelection, validate_model_selection_effort};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};

use crate::{
    AppState,
    rpc_ws::{RpcError, RpcOutcome, encode_chunk},
};

pub fn validate_effort_value(val: &Value, context: &str) -> Result<(), RpcError> {
    let selection: ModelSelection = serde_json::from_value(val.clone())
        .map_err(|_| RpcError::new(format!("{context}: Select a valid model.")))?;
    // The web client intentionally omits default effort from `options` (and some models
    // like Haiku / Droid Auto / Antigravity models have no effort ladder). Only reject
    // missing/blank model ids; missing effort falls back to the provider/model default.
    validate_model_selection_effort(&selection, false, Some(context))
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
    dispatch_with_scope(state, method, payload, request_id, out_tx, None).await
}

pub async fn dispatch_with_scope(
    state: Arc<AppState>,
    method: String,
    payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
    client_scope: Option<String>,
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
        "projects.subscribeFileChange"
        | "projects.subscribeWorkspaceChange"
        | "projects.provisionFromGitHub"
        | "git.runStackedAction"
        | "git.createDetachedWorktree" => {
            return projects_and_git::handle_stream(
                state,
                &method,
                payload,
                request_id,
                out_tx,
                client_scope,
            );
        }
        "gitLabAuth.subscribeEvents" => {
            let target_key = crate::gitlab_auth::GitLabAuthRuntime::scope_key_for(
                client_scope.as_deref(),
            );
            let mut rx = state.gitlab_auth.subscribe();
            let handle = tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok((scope_k, val)) => {
                            if scope_k != target_key {
                                continue;
                            }
                            if out_tx.send(encode_chunk(&request_id, val)).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            return RpcOutcome::Stream(handle);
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
        return RpcOutcome::Unary(
            projects_and_git::handle_with_scope(state, &method, payload, client_scope).await,
        );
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
        return features::handle_with_scope(
            state,
            &method,
            payload,
            request_id,
            out_tx,
            client_scope,
        )
        .await;
    }
    server_and_provider::handle(state, &method, payload, request_id, out_tx).await
}
