//! Phase 1 native workspace endpoints — fast directory listing and file reads
//! with canonical path containment (prevents directory traversal / symlink escape).

use std::path::{Path, PathBuf};

use axum::{
    Json,
    extract::Query,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceListQuery {
    pub root: String,
    #[serde(default)]
    pub path: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceEntry {
    pub name: String,
    pub relative_path: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceListResponse {
    pub root: String,
    pub entries: Vec<WorkspaceEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceReadQuery {
    pub root: String,
    pub path: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceReadResponse {
    pub relative_path: String,
    pub content: String,
    pub size: u64,
}

/// Resolves `relative` inside `root` and guarantees the canonicalized target
/// stays inside the canonicalized `root`.
pub fn resolve_contained_path(root: &Path, relative: &str) -> Result<(PathBuf, PathBuf), String> {
    let canonical_root = std::fs::canonicalize(root)
        .map_err(|err| format!("Workspace root not accessible: {err}"))?;
    let trimmed = relative.trim().trim_start_matches('/');
    let joined = if trimmed.is_empty() {
        canonical_root.clone()
    } else {
        canonical_root.join(trimmed)
    };
    let canonical_target =
        std::fs::canonicalize(&joined).map_err(|err| format!("Path not accessible: {err}"))?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err("Path escapes workspace root.".to_string());
    }
    Ok((canonical_root, canonical_target))
}

pub async fn list_workspace_handler(Query(query): Query<WorkspaceListQuery>) -> Response {
    let root_path = PathBuf::from(&query.root);
    let rel = query.path.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<WorkspaceListResponse, (StatusCode, String)> {
        let (canonical_root, target_dir) = resolve_contained_path(&root_path, &rel)
            .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
        let read_dir = std::fs::read_dir(&target_dir)
            .map_err(|err| (StatusCode::BAD_REQUEST, format!("Failed to read directory: {err}")))?;

        let mut entries = Vec::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let metadata = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let kind = if metadata.is_dir() {
                "directory"
            } else if metadata.is_file() {
                "file"
            } else {
                "other"
            };
            let relative_path = path
                .strip_prefix(&canonical_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            entries.push(WorkspaceEntry {
                name,
                relative_path,
                kind: kind.to_string(),
                size: if metadata.is_file() {
                    Some(metadata.len())
                } else {
                    None
                },
            });
        }
        entries.sort_by(|a, b| {
            let a_dir = a.kind == "directory";
            let b_dir = b.kind == "directory";
            b_dir.cmp(&a_dir).then_with(|| a.name.cmp(&b.name))
        });

        Ok(WorkspaceListResponse {
            root: canonical_root.to_string_lossy().to_string(),
            entries,
        })
    })
    .await;

    match result {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err((status, message))) => (status, Json(serde_json::json!({ "error": message }))).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("Worker failed: {err}") })),
        )
            .into_response(),
    }
}

pub async fn read_workspace_handler(Query(query): Query<WorkspaceReadQuery>) -> Response {
    let root_path = PathBuf::from(&query.root);
    let rel = query.path.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<WorkspaceReadResponse, (StatusCode, String)> {
        let (canonical_root, target_file) = resolve_contained_path(&root_path, &rel)
            .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
        let metadata = std::fs::metadata(&target_file)
            .map_err(|err| (StatusCode::BAD_REQUEST, format!("Cannot stat file: {err}")))?;
        if !metadata.is_file() {
            return Err((StatusCode::BAD_REQUEST, "Target path is not a file.".to_string()));
        }
        if metadata.len() > MAX_READ_BYTES {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("File exceeds {MAX_READ_BYTES} byte limit."),
            ));
        }
        let content = std::fs::read_to_string(&target_file)
            .map_err(|err| (StatusCode::BAD_REQUEST, format!("Failed to read UTF-8 file: {err}")))?;
        let relative_path = target_file
            .strip_prefix(&canonical_root)
            .unwrap_or(&target_file)
            .to_string_lossy()
            .replace('\\', "/");

        Ok(WorkspaceReadResponse {
            relative_path,
            content,
            size: metadata.len(),
        })
    })
    .await;

    match result {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err((status, message))) => (status, Json(serde_json::json!({ "error": message }))).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("Worker failed: {err}") })),
        )
            .into_response(),
    }
}
