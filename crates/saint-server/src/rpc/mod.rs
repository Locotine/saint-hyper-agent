//! Native WS RPC dispatcher covering all Saint RPC domains.

mod codex_isolation;
pub mod editor;
pub mod editor_debug;
pub mod features;
pub(crate) mod git_actions;
mod schedule;
pub(crate) mod observation;
pub(crate) mod computer_audit;
pub mod orchestration;
mod project_import;
pub(crate) mod project_scripts;
pub mod projects_and_git;
pub mod server_and_provider;
mod settings_patch;
mod prompt_suggestion;
pub(crate) mod text_generation;
mod text_prompts;

use std::sync::Arc;

use saint_contracts::{validate_model_selection_effort, ModelSelection};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};

use crate::{
    rpc_ws::{encode_chunk, RpcError, RpcOutcome},
    AppState,
};

pub(crate) struct Scratch(pub(crate) std::path::PathBuf);

impl Scratch {
    pub(crate) fn create(purpose: &'static str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("saint-{purpose}-{}", uuid::Uuid::new_v4()));
        let builder = &mut std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(builder, 0o700);
        builder.create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(%error, "Could not remove RPC scratch directory");
        }
    }
}

pub fn validate_effort_value(val: &Value, context: &str) -> Result<(), RpcError> {
    let selection: ModelSelection = serde_json::from_value(val.clone())
        .map_err(|_| RpcError::new(format!("{context}: Select a valid model.")))?;
    // The web client intentionally omits default effort from `options` (and some models
    // like Haiku / Antigravity models have no effort ladder). Only reject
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

/// Ends a stream that fell behind and lost events. The client opens it again on this code and
/// gets a fresh snapshot; carrying on would leave it with old data and no sign of it.
pub(crate) async fn end_overflowed_stream(request_id: &str, out_tx: &mpsc::Sender<String>) {
    let error = RpcError::with_code(
        "The stream fell behind; subscribe again.",
        "ORCHESTRATION_STREAM_OVERFLOW",
    )
    .with_retry_after(250);
    let _ = out_tx.send(crate::rpc_ws::encode_exit_err(request_id, &error)).await;
}

/// `rx` must be subscribed before `initial` is read, or a change in between is lost.
pub fn spawn_snapshot_broadcast_stream<T: serde::Serialize + Clone + Send + 'static>(
    initial: Value,
    mut rx: broadcast::Receiver<T>,
    request_id: String,
    out_tx: mpsc::Sender<String>,
) -> RpcOutcome {
    let handle = tokio::spawn(async move {
        if out_tx
            .send(encode_chunk(&request_id, initial))
            .await
            .is_err()
        {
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
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    end_overflowed_stream(&request_id, &out_tx).await;
                    break;
                }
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
    mut payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
    client_scope: Option<String>,
) -> RpcOutcome {
    // On a client-scoped server every request acts for one desktop; an unscoped server
    // (`None`) skips all of the checks below.
    let owner_scope = crate::client_access::ownership_scope(&state, client_scope.as_deref());
    if let Some(scope) = owner_scope.as_deref() {
        if let Err(err) = guard_scoped_request(&state, scope, &method, &payload).await {
            return RpcOutcome::Unary(Err(err));
        }
    }
    if method.starts_with("automation.")
        || method.starts_with("flow.")
        || method.starts_with("projectAgent.")
    {
        for field in [
            "modelSelection",
            "defaultModelSelection",
            "coordinatorModelSelection",
        ] {
            if let Some(selection) = payload.get_mut(field) {
                saint_sqlite::SqliteStore::normalize_model_selection(selection);
            }
        }
    }
    if method.starts_with("orchestration.") {
        return orchestration::handle_with_scope(
            state,
            &method,
            payload,
            request_id,
            out_tx,
            owner_scope,
        )
        .await;
    }
    if let Some(scope) = owner_scope.as_deref() {
        if let Some(outcome) =
            dispatch_scoped_extras(&state, scope, &method, &payload, &request_id, &out_tx).await
        {
            return outcome;
        }
    }
    match method.as_str() {
        "projects.subscribeDevServerEvents" => {
            let events = state.events.dev_servers.subscribe();
            let servers = projects_and_git::list_dev_servers_values(&state, None).await;
            let initial = serde_json::json!({
                "type": "snapshot",
                "servers": servers,
            });
            return spawn_snapshot_broadcast_stream(
                initial,
                events,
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
            let target_key =
                crate::gitlab_auth::GitLabAuthRuntime::scope_key_for(client_scope.as_deref());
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
        "browserRelay.subscribe" => {
            return state
                .browser_relay
                .serve(owner_scope, request_id, out_tx);
        }
        "browserRelay.answer" => {
            let answered = state
                .browser_relay
                .answer(owner_scope.as_deref(), &payload);
            return RpcOutcome::Unary(answered);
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
        let result =
            projects_and_git::handle_with_scope(state.clone(), &method, payload, client_scope)
                .await;
        if let (Some(scope), Ok(value)) = (owner_scope.as_deref(), result.as_ref()) {
            if method == "git.createWorktree" {
                crate::client_access::reserve_created_worktree(value, scope);
            }
        }
        return RpcOutcome::Unary(result);
    }
    if let Some(scope) = owner_scope.as_deref() {
        if matches!(method.as_str(), "terminal.open" | "terminal.restart") {
            if let Some(thread_id) = payload.get("threadId").and_then(Value::as_str) {
                // Remembered before the open so the opener's own output is never filtered
                // away; the item check above already refused another client's thread.
                crate::client_access::remember_terminal_opener(&state, scope, thread_id);
            }
        }
    }
    if method.starts_with("terminal.")
        || method.starts_with("todo.")
        || method.starts_with("automation.")
        || method.starts_with("flow.")
        || method.starts_with("ledger.")
        || method.starts_with("sap.")
        || method.starts_with("cyberSecurity.")
        || method.starts_with("learning.")
        || method.starts_with("library.")
        || method.starts_with("projectAgent.")
    {
                let mut outcome = features::handle_with_scope(
            state.clone(),
            &method,
            payload,
            request_id,
            out_tx,
            client_scope,
        )
        .await;
        if method == "projectAgent.listSummaries" {
            if let (Some(scope), RpcOutcome::Unary(Ok(reply))) =
                (owner_scope.as_deref(), &mut outcome)
            {
                crate::client_access::scope_hub_summaries_to_client(&state, scope, reply);
            }
        }
        return outcome;
    }
    let state = match owner_scope.as_deref() {
        Some(desktop) if method.contains("McpConnector") => {
            Arc::new(server_and_provider::mcp::for_desktop(&state, Some(desktop)))
        }
        _ => state,
    };
    server_and_provider::handle(state, &method, payload, request_id, out_tx).await
}

/// Refuses a scoped request that names a folder or an item another client owns (the path
/// guard and the `requireClient*` checks of the TypeScript `wsRpc.ts`). The checks touch the
/// filesystem (symlink resolution), so they run off the async runtime.
async fn guard_scoped_request(
    state: &Arc<AppState>,
    scope: &str,
    method: &str,
    payload: &Value,
) -> Result<(), RpcError> {
    if crate::client_access::client_path_fields(method).is_empty()
        && !crate::client_access::has_item_checks(method)
    {
        return Ok(());
    }
    let state = state.clone();
    let scope = scope.to_string();
    let method = method.to_string();
    let payload = payload.clone();
    tokio::task::spawn_blocking(move || {
        crate::client_access::guard_client_paths(&state, &scope, &method, &payload)?;
        crate::client_access::require_client_items(&state, &scope, &method, &payload)
    })
    .await
    .map_err(|_| RpcError::new("Access check failed."))?
}

/// Scoped replacements for streams that would otherwise show every client's data.
async fn dispatch_scoped_extras(
    state: &Arc<AppState>,
    scope: &str,
    method: &str,
    _payload: &Value,
    request_id: &str,
    out_tx: &mpsc::Sender<String>,
) -> Option<RpcOutcome> {
    match method {
        "terminal.subscribeEvents" => {
            let mut rx = state.terminal.subscribe();
            let state = state.clone();
            let scope = scope.to_string();
            let request_id = request_id.to_string();
            let out_tx = out_tx.clone();
            Some(RpcOutcome::Stream(tokio::spawn(async move {
                // Terminal output is high-frequency: a thread's visibility is cached (a
                // thread never changes project); a hidden one is re-read at most every 2 s,
                // so a draft thread created by this client shows up promptly.
                let mut visibility: std::collections::HashMap<String, (bool, std::time::Instant)> =
                    std::collections::HashMap::new();
                loop {
                    match rx.recv().await {
                        Ok(event) => {
                            let Ok(value) = serde_json::to_value(event) else {
                                continue;
                            };
                            let Some(thread_id) = value
                                .get("threadId")
                                .and_then(Value::as_str)
                                .map(ToString::to_string)
                            else {
                                continue;
                            };
                            let cached =
                                visibility.get(&thread_id).copied().filter(|(visible, at)| {
                                    *visible || at.elapsed() < std::time::Duration::from_secs(2)
                                });
                            let visible = match cached {
                                Some((visible, _)) => visible,
                                None => {
                                    let visible_state = state.clone();
                                    let visible_scope = scope.clone();
                                    let id = thread_id.clone();
                                    let visible = tokio::task::spawn_blocking(move || {
                                        let model = crate::client_access::ClientReadModel::load(
                                            &visible_state,
                                        );
                                        crate::client_access::terminal_visible(
                                            &model,
                                            &visible_scope,
                                            &id,
                                        )
                                    })
                                    .await
                                    .unwrap_or(false);
                                    visibility
                                        .insert(thread_id, (visible, std::time::Instant::now()));
                                    visible
                                }
                            };
                            if !visible {
                                continue;
                            }
                            if out_tx.send(encode_chunk(&request_id, value)).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            })))
        }
        _ => None,
    }
}

#[tokio::test]
async fn a_snapshot_stream_that_lost_events_asks_the_client_to_subscribe_again() {
    let (events, rx) = broadcast::channel::<u32>(2);
    for n in 0..5 {
        events.send(n).unwrap();
    }
    let (out_tx, mut out) = mpsc::channel(8);
    let _stream = spawn_snapshot_broadcast_stream(Value::Null, rx, "1".into(), out_tx);
    assert!(out.recv().await.unwrap().contains("Chunk"));
    let exit: Value = serde_json::from_str(&out.recv().await.unwrap()).unwrap();
    let error = &exit["exit"]["cause"][0]["error"];
    assert_eq!(error["code"], "ORCHESTRATION_STREAM_OVERFLOW");
    assert_eq!(error["retryable"], true);
    assert_eq!(out.recv().await, None);
}
