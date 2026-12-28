//! Phase 1 native Git HTTP routes backed by `saint-git`.

use std::path::PathBuf;

use axum::{
    Json,
    extract::Query,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCwdQuery {
    pub cwd: String,
}

pub async fn git_status_handler(Query(query): Query<GitCwdQuery>) -> Response {
    let cwd = PathBuf::from(query.cwd);
    match tokio::task::spawn_blocking(move || saint_git::git_workspace_status(&cwd)).await {
        Ok(Ok(summary)) => Json(summary).into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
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

pub async fn git_branches_handler(Query(query): Query<GitCwdQuery>) -> Response {
    let cwd = PathBuf::from(query.cwd);
    match tokio::task::spawn_blocking(move || saint_git::git_list_branches(&cwd)).await {
        Ok(Ok(branches)) => Json(branches).into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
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
