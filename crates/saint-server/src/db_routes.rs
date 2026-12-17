//! Phase 2 read-only SQLite HTTP endpoints backed by `saint-sqlite`.

use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use crate::AppState;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectFilterQuery {
    pub project_id: Option<String>,
}

fn require_db_path(state: &AppState) -> Result<PathBuf, Response> {
    state.db_path.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "db_not_configured",
                "message": "Set SAINT_RUST_DB_PATH to enable native SQLite routes."
            })),
        )
            .into_response()
    })
}

async fn run_db<T, F>(state: &AppState, op: F) -> Response
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce(&saint_sqlite::SqliteStore) -> Result<T, saint_sqlite::SqliteStoreError>
        + Send
        + 'static,
{
    let db_path = match require_db_path(state) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let result = tokio::task::spawn_blocking(move || {
        let store = saint_sqlite::SqliteStore::open_read_only(&db_path)?;
        op(&store)
    })
    .await;

    match result {
        Ok(Ok(data)) => Json(data).into_response(),
        Ok(Err(err)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("Worker failed: {err}") })),
        )
            .into_response(),
    }
}

pub async fn list_projects_handler(State(state): State<Arc<AppState>>) -> Response {
    run_db(&state, |store| store.list_projects()).await
}

pub async fn list_threads_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ProjectFilterQuery>,
) -> Response {
    run_db(&state, move |store| {
        store.list_threads(query.project_id.as_deref())
    })
    .await
}

pub async fn list_todos_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ProjectFilterQuery>,
) -> Response {
    run_db(&state, move |store| {
        store.list_todos(query.project_id.as_deref())
    })
    .await
}

pub async fn list_flows_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ProjectFilterQuery>,
) -> Response {
    run_db(&state, move |store| {
        store.list_flow_runs(query.project_id.as_deref())
    })
    .await
}

pub async fn list_automations_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ProjectFilterQuery>,
) -> Response {
    run_db(&state, move |store| {
        store.list_automations(query.project_id.as_deref())
    })
    .await
}
