//! Native HTTP routes replacing `apps/server/src/http.ts`:
//! - `/ws/negotiate`
//! - `/api/workspace/upload` & `/api/workspace/download`
//! - `/api/attachments/*`
//! - `/api/local-image`
//! - `/api/desktop/shutdown`
//! - Static Web UI SPA serving from `config.static_dir` (`apps/web/dist`)

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use axum::{
    Json,
    body::Body,
    extract::{Query, State},
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{
            ACCEPT_ENCODING, ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS,
            ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL,
            CONTENT_DISPOSITION, CONTENT_ENCODING, CONTENT_TYPE, ETAG, IF_NONE_MATCH, ORIGIN, VARY,
        },
    },
    response::{IntoResponse, Response},
};
use serde_json::json;

use crate::{AppState, auth};

pub const WS_PROTOCOL_EPOCH: i64 = 1;
pub const WS_PROTOCOL_MIN_REVISION: i64 = 3;
pub const WS_PROTOCOL_MAX_REVISION: i64 = 3;

pub const WS_SERVER_CAPABILITIES: &[&str] = &[
    "orchestration.cursor-safe-streams",
    "orchestration.thread-detail-snapshot",
    "rpc.typed-errors",
    "git.worktree-setup-progress",
    "projects.github-provisioning",
    "projects.file-watch",
    "projects.workspace-watch",
    "orchestration.turn-dispatch-settlement",
    "orchestration.thread-goal-visible-start",
    "git.action-recovery",
    "server.runtime-status",
    "transport.http-negotiate",
];

pub fn resolve_contained_path(root: &Path, relative: &str) -> Result<PathBuf, &'static str> {
    if relative.is_empty() || relative.contains('\0') {
        return Err("Invalid path.");
    }
    let rel_path = Path::new(relative);
    if rel_path.is_absolute() {
        return Err("Absolute path is not allowed.");
    }
    for comp in rel_path.components() {
        if matches!(comp, std::path::Component::ParentDir) {
            return Err("Path traversal is not allowed.");
        }
    }
    let canonical_root = std::fs::canonicalize(root).map_err(|_| "Workspace root does not exist.")?;
    let candidate = canonical_root.join(rel_path);
    if let Ok(canon) = std::fs::canonicalize(&candidate) {
        if !canon.starts_with(&canonical_root) {
            return Err("Path escapes workspace root.");
        }
        Ok(canon)
    } else {
        Ok(candidate)
    }
}

pub fn attach_dev_cors_headers(resp: &mut Response, req_headers: &HeaderMap) {
    let Some(origin) = req_headers.get(ORIGIN).and_then(|v| v.to_str().ok()) else {
        return;
    };
    let trimmed = origin.trim().trim_end_matches('/');
    let dev_origin = std::env::var("VITE_DEV_SERVER_URL").ok();
    let allowed = dev_origin
        .as_deref()
        .is_some_and(|d| d.trim_end_matches('/') == trimmed)
        || matches!(
            trimmed,
            "http://tauri.localhost"
                | "https://tauri.localhost"
                | "tauri://localhost"
                | "saint://app"
                | "saint-beta://app"
                | "saint-canary://app"
                | "saint-cua://app"
        )
        || trimmed.starts_with("http://127.0.0.1:")
        || trimmed == "http://127.0.0.1"
        || trimmed.starts_with("http://localhost:")
        || trimmed == "http://localhost"
        || trimmed.starts_with("http://[::1]:")
        || trimmed == "http://[::1]";
    if allowed {
        if let Ok(hv) = HeaderValue::from_str(origin) {
            resp.headers_mut().insert(ACCESS_CONTROL_ALLOW_ORIGIN, hv);
            resp.headers_mut()
                .insert(ACCESS_CONTROL_ALLOW_CREDENTIALS, HeaderValue::from_static("true"));
            resp.headers_mut().insert(
                ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("content-type, authorization"),
            );
            resp.headers_mut().insert(
                ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, POST, OPTIONS"),
            );
            resp.headers_mut()
                .insert(VARY, HeaderValue::from_static("Origin"));
        }
    }
}

pub async fn options_cors_preflight(headers: HeaderMap) -> Response {
    let mut resp = StatusCode::NO_CONTENT.into_response();
    attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn get_ws_negotiate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let epoch = params
        .get("x-saint-protocol-epoch")
        .and_then(|v| v.parse::<i64>().ok());
    let min_rev = params
        .get("x-saint-protocol-min-revision")
        .and_then(|v| v.parse::<i64>().ok());
    let max_rev = params
        .get("x-saint-protocol-max-revision")
        .and_then(|v| v.parse::<i64>().ok());

    if let (Some(e), Some(lo), Some(hi)) = (epoch, min_rev, max_rev) {
        if e != WS_PROTOCOL_EPOCH || hi < WS_PROTOCOL_MIN_REVISION || lo > WS_PROTOCOL_MAX_REVISION {
            return (
                StatusCode::UPGRADE_REQUIRED,
                Json(json!({
                    "code": "WS_PROTOCOL_INCOMPATIBLE",
                    "message": "Client and server WebSocket protocol versions are incompatible.",
                    "action": if e > WS_PROTOCOL_EPOCH || lo > WS_PROTOCOL_MAX_REVISION { "update-server" } else { "update-client" },
                    "retryable": false,
                    "serverBuild": state.config.server_build,
                    "protocolEpoch": WS_PROTOCOL_EPOCH,
                    "minRevision": WS_PROTOCOL_MIN_REVISION,
                    "maxRevision": WS_PROTOCOL_MAX_REVISION,
                })),
            )
                .into_response();
        }
    }

    let mut resp = Json(json!({
        "protocolEpoch": WS_PROTOCOL_EPOCH,
        "negotiatedRevision": WS_PROTOCOL_MAX_REVISION,
        "serverBuild": state.config.server_build,
        "serverInstanceId": state.config.server_instance_id,
        "capabilities": WS_SERVER_CAPABILITIES,
    }))
    .into_response();
    attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn post_workspace_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    if state.config.requires_auth() && auth::authenticate_headers(&state, &headers).is_none() {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Authentication required." }))).into_response();
    }
    let Some(cwd) = params.get("cwd").filter(|s| !s.trim().is_empty()) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Missing cwd query parameter." }))).into_response();
    };
    let name = params
        .get("name")
        .or_else(|| params.get("relativePath"))
        .map(String::as_str)
        .unwrap_or("upload.bin");
    let target_dir = params.get("dir").map(String::as_str).unwrap_or("");
    let relative = if target_dir.is_empty() {
        name.to_string()
    } else {
        format!("{}/{}", target_dir.trim_matches('/'), name.trim_start_matches('/'))
    };
    let target = match resolve_contained_path(Path::new(cwd), &relative) {
        Ok(p) => p,
        Err(msg) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response(),
    };
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(err) = tokio::fs::write(&target, &body).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to write uploaded file: {err}") })),
        )
            .into_response();
    }
    (
        StatusCode::CREATED,
        Json(json!({
            "relativePath": relative,
            "sizeBytes": body.len(),
        })),
    )
        .into_response()
}

pub async fn get_workspace_download(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if state.config.requires_auth() && auth::authenticate_headers(&state, &headers).is_none() {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Authentication required." }))).into_response();
    }
    let Some(cwd) = params.get("cwd").filter(|s| !s.trim().is_empty()) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Missing cwd query parameter." }))).into_response();
    };
    let Some(rel) = params.get("path").or_else(|| params.get("relativePath")) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Missing path query parameter." }))).into_response();
    };
    let target = match resolve_contained_path(Path::new(cwd), rel) {
        Ok(p) => p,
        Err(msg) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response(),
    };
    let sanitize_filename = |name: &str| -> String {
        name.chars()
            .map(|c| if matches!(c, '"' | '\\' | '\r' | '\n' | '/') { '_' } else { c })
            .collect()
    };
    if target.is_dir() {
        let dir_name = target
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("folder");
        let zip_name = format!("{}.zip", sanitize_filename(dir_name));
        let tmp_zip = std::env::temp_dir().join(format!(
            "saint-dl-{}.zip",
            uuid::Uuid::new_v4().simple()
        ));
        let parent = target.parent().unwrap_or_else(|| Path::new(cwd));
        let zipped = tokio::process::Command::new("zip")
            .arg("-rq")
            .arg(&tmp_zip)
            .arg(dir_name)
            .current_dir(parent)
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false)
            || tokio::process::Command::new("python3")
                .args(["-m", "zipfile", "-c"])
                .arg(&tmp_zip)
                .arg(dir_name)
                .current_dir(parent)
                .status()
                .await
                .map(|s| s.success())
                .unwrap_or(false);
        if !zipped {
            let _ = tokio::fs::remove_file(&tmp_zip).await;
            return (
                StatusCode::NOT_IMPLEMENTED,
                Json(json!({ "error": "Neither zip nor python3 is available to archive directories." })),
            )
                .into_response();
        }
        let bytes = tokio::fs::read(&tmp_zip).await;
        let _ = tokio::fs::remove_file(&tmp_zip).await;
        return match bytes {
            Ok(data) => {
                let mut resp = Response::new(Body::from(data));
                *resp.status_mut() = StatusCode::OK;
                resp.headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("application/zip"));
                if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{zip_name}\""))
                {
                    resp.headers_mut().insert(CONTENT_DISPOSITION, cd);
                }
                resp
            }
            Err(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to read zipped directory." })),
            )
                .into_response(),
        };
    }
    match tokio::fs::read(&target).await {
        Ok(bytes) => {
            let mime = mime_guess::from_path(&target).first_or_octet_stream();
            let file_name = target
                .file_name()
                .and_then(|s| s.to_str())
                .map(&sanitize_filename)
                .unwrap_or_else(|| "download".to_string());
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = StatusCode::OK;
            if let Ok(hv) = HeaderValue::from_str(mime.as_ref()) {
                resp.headers_mut().insert(CONTENT_TYPE, hv);
            }
            if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{file_name}\"")) {
                resp.headers_mut().insert(CONTENT_DISPOSITION, cd);
            }
            resp
        }
        Err(_) => (StatusCode::NOT_FOUND, Json(json!({ "error": "File not found." }))).into_response(),
    }
}

pub async fn get_attachment(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Path(rel): axum::extract::Path<String>,
) -> Response {
    if state.config.requires_auth() && auth::authenticate_headers(&state, &headers).is_none() {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Authentication required." }))).into_response();
    }
    let target = match resolve_contained_path(&state.config.attachments_dir, &rel) {
        Ok(p) => p,
        Err(msg) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response(),
    };
    match tokio::fs::read(&target).await {
        Ok(bytes) => {
            let mime = mime_guess::from_path(&target).first_or_octet_stream();
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = StatusCode::OK;
            if let Ok(hv) = HeaderValue::from_str(mime.as_ref()) {
                resp.headers_mut().insert(CONTENT_TYPE, hv);
            }
            resp
        }
        Err(_) => (StatusCode::NOT_FOUND, Json(json!({ "error": "Attachment not found." }))).into_response(),
    }
}

pub async fn get_local_image(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if state.config.requires_auth() && auth::authenticate_headers(&state, &headers).is_none() {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Authentication required." }))).into_response();
    }
    let Some(raw_path) = params.get("path").map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Missing path query parameter." }))).into_response();
    };
    let target = if let Some(cwd) = params.get("cwd").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if Path::new(raw_path).is_absolute() {
            let Ok(canon_root) = std::fs::canonicalize(cwd) else {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Workspace root does not exist." }))).into_response();
            };
            let Ok(canon_file) = std::fs::canonicalize(raw_path) else {
                return (StatusCode::NOT_FOUND, Json(json!({ "error": "File not found." }))).into_response();
            };
            if !canon_file.starts_with(&canon_root) {
                return (StatusCode::FORBIDDEN, Json(json!({ "error": "Path escapes workspace root." }))).into_response();
            }
            canon_file
        } else {
            match resolve_contained_path(Path::new(cwd), raw_path) {
                Ok(p) => p,
                Err(msg) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response(),
            }
        }
    } else {
        let Ok(canon_file) = std::fs::canonicalize(raw_path) else {
            return (StatusCode::NOT_FOUND, Json(json!({ "error": "File not found." }))).into_response();
        };
        let allowed_roots = [
            std::fs::canonicalize(&state.config.base_dir).ok(),
            std::fs::canonicalize(&state.config.attachments_dir).ok(),
            std::fs::canonicalize(std::env::temp_dir()).ok(),
        ];
        if !allowed_roots
            .iter()
            .flatten()
            .any(|root| canon_file.starts_with(root))
        {
            return (StatusCode::FORBIDDEN, Json(json!({ "error": "Path is outside allowed preview roots." }))).into_response();
        }
        canon_file
    };
    match tokio::fs::read(&target).await {
        Ok(bytes) => {
            let mime = mime_guess::from_path(&target).first_or_octet_stream();
            let total = bytes.len();
            if let Some(range_hdr) = headers.get("range").and_then(|v| v.to_str().ok()) {
                if let Some(spec) = range_hdr.strip_prefix("bytes=") {
                    if let Some((start_s, end_s)) = spec.split_once('-') {
                        if let Ok(start) = start_s.trim().parse::<usize>() {
                            let end = end_s
                                .trim()
                                .parse::<usize>()
                                .ok()
                                .map(|e| e.min(total.saturating_sub(1)))
                                .unwrap_or_else(|| total.saturating_sub(1));
                            if start <= end && start < total {
                                let slice = bytes[start..=end].to_vec();
                                let mut resp = Response::new(Body::from(slice));
                                *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
                                if let Ok(hv) = HeaderValue::from_str(mime.as_ref()) {
                                    resp.headers_mut().insert(CONTENT_TYPE, hv);
                                }
                                resp.headers_mut().insert(
                                    axum::http::header::ACCEPT_RANGES,
                                    HeaderValue::from_static("bytes"),
                                );
                                if let Ok(cr) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")) {
                                    resp.headers_mut().insert(axum::http::header::CONTENT_RANGE, cr);
                                }
                                attach_dev_cors_headers(&mut resp, &headers);
                                return resp;
                            }
                        }
                    }
                }
            }
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = StatusCode::OK;
            if let Ok(hv) = HeaderValue::from_str(mime.as_ref()) {
                resp.headers_mut().insert(CONTENT_TYPE, hv);
            }
            resp.headers_mut().insert(
                axum::http::header::ACCEPT_RANGES,
                HeaderValue::from_static("bytes"),
            );
            attach_dev_cors_headers(&mut resp, &headers);
            resp
        }
        Err(_) => (StatusCode::NOT_FOUND, Json(json!({ "error": "File not found." }))).into_response(),
    }
}

pub async fn post_attachment_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    if state.config.requires_auth() && auth::authenticate_headers(&state, &headers).is_none() {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Authentication required." }))).into_response();
    }
    let thread_id = params
        .get("threadId")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("thread");
    let raw_name = params
        .get("name")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("attachment.bin");
    let mime_type = params
        .get("mimeType")
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            headers
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| mime_guess::from_path(raw_name).first_or_octet_stream().to_string())
        });
    let kind = params
        .get("type")
        .map(|s| s.trim())
        .filter(|s| matches!(*s, "image" | "file"))
        .unwrap_or_else(|| if mime_type.starts_with("image/") { "image" } else { "file" });
    let safe_thread: String = thread_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let id = format!("{safe_thread}-{}", uuid::Uuid::new_v4());
    let ext = Path::new(raw_name)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| e.len() <= 16 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let file_name = format!("{id}{ext}");
    let _ = std::fs::create_dir_all(&state.config.attachments_dir);
    let target = state.config.attachments_dir.join(&file_name);
    if let Err(err) = tokio::fs::write(&target, &body).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to save attachment: {err}") })),
        )
            .into_response();
    }
    let mut resp = (
        StatusCode::CREATED,
        Json(json!({
            "type": kind,
            "id": id,
            "name": raw_name,
            "mimeType": mime_type,
            "sizeBytes": body.len(),
        })),
    )
        .into_response();
    attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn post_attachment_cancel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if state.config.requires_auth() && auth::authenticate_headers(&state, &headers).is_none() {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Authentication required." }))).into_response();
    }
    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let id = parsed
        .get("id")
        .or_else(|| parsed.get("attachmentId"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let mut cancelled = false;
    if !id.is_empty() && !id.contains('/') && !id.contains('\\') && !id.contains("..") {
        if let Ok(rd) = std::fs::read_dir(&state.config.attachments_dir) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if (name == id || name.starts_with(&format!("{id}.")))
                    && std::fs::remove_file(entry.path()).is_ok()
                {
                    cancelled = true;
                }
            }
        }
    }
    let mut resp = Json(json!({ "cancelled": cancelled })).into_response();
    attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn post_desktop_shutdown(headers: HeaderMap) -> Response {
    let Ok(expected) = std::env::var("SAINT_DESKTOP_SHUTDOWN_TOKEN") else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Not Found" }))).into_response();
    };
    if expected.trim().is_empty() {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Not Found" }))).into_response();
    }
    let provided = auth::parse_bearer(&headers);
    if provided.as_deref() != Some(expected.as_str()) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Unauthorized" }))).into_response();
    }
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        std::process::exit(0);
    });
    (StatusCode::ACCEPTED, Json(json!({ "accepted": true }))).into_response()
}

pub async fn serve_static_or_spa(
    state: &AppState,
    path: &str,
    headers: &HeaderMap,
) -> Response {
    if path.starts_with("/api/") || path == "/api" || path.starts_with("/ws/") || path == "/ws" {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "not_found", "path": path })),
        )
            .into_response();
    }
    let static_dir = &state.config.static_dir;
    if !static_dir.is_dir() {
        return (
            StatusCode::NOT_FOUND,
            "Saint web UI bundle not found. Run `bun run --cwd apps/web build` or pass --static-dir.",
        )
            .into_response();
    }
    let trimmed = path.trim_start_matches('/');
    let is_hashed_asset = trimmed.starts_with("assets/");
    let candidate = if trimmed.is_empty() {
        static_dir.join("index.html")
    } else {
        match resolve_contained_path(static_dir, trimmed) {
            Ok(p) if p.is_file() => p,
            _ => static_dir.join("index.html"),
        }
    };

    let accept_enc = headers
        .get(ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let (serve_path, content_encoding): (PathBuf, Option<&'static str>) = {
        let br_path = PathBuf::from(format!("{}.br", candidate.display()));
        let gz_path = PathBuf::from(format!("{}.gz", candidate.display()));
        if accept_enc.contains("br") && br_path.is_file() {
            (br_path, Some("br"))
        } else if accept_enc.contains("gzip") && gz_path.is_file() {
            (gz_path, Some("gzip"))
        } else {
            (candidate.clone(), None)
        }
    };

    let etag = tokio::fs::metadata(&serve_path).await.ok().map(|m| {
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        format!("W/\"{}-{}\"", m.len(), mtime)
    });
    if let (Some(ref tag), Some(inm)) = (
        &etag,
        headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()),
    ) {
        if inm.trim() == tag.as_str() {
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::NOT_MODIFIED;
            if let Ok(hv) = HeaderValue::from_str(tag) {
                resp.headers_mut().insert(ETAG, hv);
            }
            return resp;
        }
    }

    match tokio::fs::read(&serve_path).await {
        Ok(bytes) => {
            let mime = mime_guess::from_path(&candidate).first_or_octet_stream();
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = StatusCode::OK;
            if let Ok(hv) = HeaderValue::from_str(mime.as_ref()) {
                resp.headers_mut().insert(CONTENT_TYPE, hv);
            }
            if let Some(enc) = content_encoding {
                resp.headers_mut()
                    .insert(CONTENT_ENCODING, HeaderValue::from_static(enc));
                resp.headers_mut()
                    .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
            }
            resp.headers_mut().insert(
                CACHE_CONTROL,
                HeaderValue::from_static(if is_hashed_asset {
                    "public, max-age=31536000, immutable"
                } else {
                    "no-cache"
                }),
            );
            if let Some(ref tag) = etag {
                if let Ok(hv) = HeaderValue::from_str(tag) {
                    resp.headers_mut().insert(ETAG, hv);
                }
            }
            resp
        }
        Err(_) => (StatusCode::NOT_FOUND, "Not Found").into_response(),
    }
}

/// Standalone non-relay probe response so the web client does not trigger 404 noise.
/// Intentionally omits the `X-Saint-Lan-Relay: 1` header so the client knows no relay is active.
pub async fn get_remote_ssh_state(headers: HeaderMap) -> Response {
    let mut resp = (StatusCode::OK, Json(json!({ "hosts": [] }))).into_response();
    attach_dev_cors_headers(&mut resp, &headers);
    resp
}

/// Standalone non-relay session probe response.
pub async fn get_lan_relay_session(headers: HeaderMap) -> Response {
    let mut resp = (StatusCode::OK, Json(json!({ "authenticated": false }))).into_response();
    attach_dev_cors_headers(&mut resp, &headers);
    resp
}
