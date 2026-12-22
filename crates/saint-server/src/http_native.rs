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

use base64::Engine as _;
use axum::{
    body::Body,
    extract::{Query, State},
    http::{
        header::{
            ACCEPT_ENCODING, ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS,
            ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL,
            CONTENT_DISPOSITION, CONTENT_ENCODING, CONTENT_TYPE, ETAG, IF_NONE_MATCH, ORIGIN, VARY,
        },
        HeaderMap, HeaderValue, StatusCode,
    },
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

use crate::{auth, AppState};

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

const MAX_ATTACHMENT_THREAD_BYTES: i64 = 250 * 1024 * 1024;
const MAX_ATTACHMENT_GLOBAL_BYTES: i64 = 2 * 1024 * 1024 * 1024;
const MAX_CANCEL_BODY_BYTES: usize = 16 * 1024;

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Pure-Rust PKZIP 2.0 archive builder (Store method + IEEE CRC32 + UTF-8 flag bit 11).
/// Works identically across Windows, macOS, and Linux without external `zip`/`python3` tools.
pub fn build_zip_archive(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central_dir = Vec::new();

    for (raw_name, data) in entries {
        let name = raw_name.replace('\\', "/");
        let name_bytes = name.as_bytes();
        let crc = crc32_ieee(data);
        let size = data.len() as u32;
        let offset = out.len() as u32;

        // Local File Header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // GP flag: UTF-8 filename
        out.extend_from_slice(&0u16.to_le_bytes()); // method: Store
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central Directory Entry
        central_dir.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central_dir.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central_dir.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // method: Store
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod time
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod date
        central_dir.extend_from_slice(&crc.to_le_bytes());
        central_dir.extend_from_slice(&size.to_le_bytes());
        central_dir.extend_from_slice(&size.to_le_bytes());
        central_dir.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central_dir.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central_dir.extend_from_slice(&offset.to_le_bytes());
        central_dir.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central_dir.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&central_dir);

    // End of Central Directory Record
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // start disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    out
}

fn rfc5987_content_disposition(filename: &str) -> String {
    let ascii_fallback: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded: String = filename
        .as_bytes()
        .iter()
        .map(|&b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}")
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn accepts_encoding(header_val: &str, token: &str) -> bool {
    for part in header_val.split(',') {
        let mut segments = part.split(';');
        let Some(enc) = segments.next().map(str::trim) else {
            continue;
        };
        if !enc.eq_ignore_ascii_case(token) {
            continue;
        }
        let mut q = 1.0_f32;
        for param in segments {
            if let Some((k, v)) = param.split_once('=') {
                if k.trim().eq_ignore_ascii_case("q") {
                    if let Ok(parsed) = v.trim().parse::<f32>() {
                        q = parsed;
                    }
                }
            }
        }
        return q > 0.0;
    }
    false
}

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
    let canonical_root =
        std::fs::canonicalize(root).map_err(|_| "Workspace root does not exist.")?;
    let candidate = canonical_root.join(rel_path);
    if let Ok(canon) = std::fs::canonicalize(&candidate) {
        if !canon.starts_with(&canonical_root) {
            return Err("Path escapes workspace root.");
        }
        Ok(canon)
    } else {
        // Canonicalize nearest existing ancestor to catch symlink escapes on not-yet-existing files.
        let mut ancestor = candidate.parent();
        while let Some(dir) = ancestor {
            if dir.exists() {
                let canon_ancestor =
                    std::fs::canonicalize(dir).map_err(|_| "Path escapes workspace root.")?;
                if !canon_ancestor.starts_with(&canonical_root) {
                    return Err("Path escapes workspace root.");
                }
                break;
            }
            ancestor = dir.parent();
        }
        Ok(candidate)
    }
}

pub fn attach_dev_cors_headers(resp: &mut Response, req_headers: &HeaderMap) {
    attach_cors_headers_with_public(resp, req_headers, None);
}

pub fn attach_cors_headers_with_public(
    resp: &mut Response,
    req_headers: &HeaderMap,
    public_url: Option<&str>,
) {
    let Some(origin) = req_headers.get(ORIGIN).and_then(|v| v.to_str().ok()) else {
        return;
    };
    let trimmed = origin.trim().trim_end_matches('/');
    let dev_origin = std::env::var("VITE_DEV_SERVER_URL").ok();
    let env_public = std::env::var("SAINT_PUBLIC_URL").ok();
    let pub_origin = public_url.or(env_public.as_deref()).and_then(|u| {
        reqwest::Url::parse(u.trim())
            .ok()
            .map(|parsed| parsed.origin().ascii_serialization())
    });
    let allowed = dev_origin
        .as_deref()
        .is_some_and(|d| d.trim_end_matches('/') == trimmed)
        || pub_origin.as_deref().is_some_and(|p| p == trimmed)
        || matches!(
            trimmed,
            "http://tauri.localhost"
                | "https://tauri.localhost"
                | "tauri://localhost"
                | "saint://app"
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
            resp.headers_mut().insert(
                ACCESS_CONTROL_ALLOW_CREDENTIALS,
                HeaderValue::from_static("true"),
            );
            resp.headers_mut().insert(
                ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("content-type, authorization, x-saint-client-id"),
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

fn is_authorized(state: &AppState, headers: &HeaderMap, query: Option<&str>) -> bool {
    !state.config.requires_auth() || auth::authenticate_request(state, headers, query).is_some()
}

fn unauthorized_response(headers: &HeaderMap) -> Response {
    let mut resp = (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "Authentication required." })),
    )
        .into_response();
    attach_dev_cors_headers(&mut resp, headers);
    resp
}

pub async fn get_ws_negotiate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    if auth::should_reject_untrusted_origin(&headers, &state.config) {
        let mut resp = (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Trusted request origin required." })),
        )
            .into_response();
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        attach_cors_headers_with_public(&mut resp, &headers, state.config.public_url.as_deref());
        return resp;
    }

    let pairs = crate::rpc_ws::parse_query_pairs(uri.query());
    let first = |k: &str| {
        pairs
            .iter()
            .find(|(pk, _)| pk == k)
            .map(|(_, v)| v.as_str())
    };
    let epoch = first("x-saint-protocol-epoch").and_then(|v| v.parse::<i64>().ok());
    let min_rev = first("x-saint-protocol-min-revision").and_then(|v| v.parse::<i64>().ok());
    let max_rev = first("x-saint-protocol-max-revision").and_then(|v| v.parse::<i64>().ok());

    if let (Some(e), Some(lo), Some(hi)) = (epoch, min_rev, max_rev) {
        if lo > hi {
            let mut resp = (
                StatusCode::UPGRADE_REQUIRED,
                Json(json!({
                    "_tag": "WsCompatibilityError",
                    "code": "WS_PROTOCOL_INCOMPATIBLE",
                    "message": "Invalid WebSocket protocol revision range.",
                    "action": "reload",
                    "retryable": false,
                    "serverBuild": state.config.server_build,
                    "protocolEpoch": WS_PROTOCOL_EPOCH,
                    "minRevision": WS_PROTOCOL_MIN_REVISION,
                    "maxRevision": WS_PROTOCOL_MAX_REVISION,
                })),
            )
                .into_response();
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            attach_cors_headers_with_public(
                &mut resp,
                &headers,
                state.config.public_url.as_deref(),
            );
            return resp;
        }
        if e != WS_PROTOCOL_EPOCH || hi < WS_PROTOCOL_MIN_REVISION || lo > WS_PROTOCOL_MAX_REVISION
        {
            let mut resp = (
                StatusCode::UPGRADE_REQUIRED,
                Json(json!({
                    "_tag": "WsCompatibilityError",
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
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            attach_cors_headers_with_public(
                &mut resp,
                &headers,
                state.config.public_url.as_deref(),
            );
            return resp;
        }
    }

    let missing_caps: Vec<String> = pairs
        .iter()
        .filter(|(k, _)| k == "x-saint-required-capability")
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty() && !WS_SERVER_CAPABILITIES.contains(&v.as_str()))
        .collect();
    if !missing_caps.is_empty() {
        let mut resp = (
            StatusCode::UPGRADE_REQUIRED,
            Json(json!({
                "_tag": "WsCompatibilityError",
                "code": "WS_CAPABILITIES_INCOMPATIBLE",
                "message": format!("Server is missing required capabilities: {}", missing_caps.join(", ")),
                "action": "update-server",
                "retryable": false,
                "serverBuild": state.config.server_build,
                "protocolEpoch": WS_PROTOCOL_EPOCH,
                "minRevision": WS_PROTOCOL_MIN_REVISION,
                "maxRevision": WS_PROTOCOL_MAX_REVISION,
            })),
        )
            .into_response();
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        attach_cors_headers_with_public(&mut resp, &headers, state.config.public_url.as_deref());
        return resp;
    }

    let negotiated_revision = max_rev
        .map(|hi| hi.min(WS_PROTOCOL_MAX_REVISION))
        .unwrap_or(WS_PROTOCOL_MAX_REVISION);
    let mut resp = Json(json!({
        "protocolEpoch": WS_PROTOCOL_EPOCH,
        "negotiatedRevision": negotiated_revision,
        "serverBuild": state.config.server_build,
        "serverInstanceId": state.config.server_instance_id,
        "capabilities": WS_SERVER_CAPABILITIES,
    }))
    .into_response();
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    attach_cors_headers_with_public(&mut resp, &headers, state.config.public_url.as_deref());
    resp
}

fn error_response(status: StatusCode, message: &str, headers: &HeaderMap) -> Response {
    let mut resp = (status, Json(json!({ "error": message }))).into_response();
    attach_dev_cors_headers(&mut resp, headers);
    resp
}

/// The answer to an upload that may not happen. A page of any other site can post here from the
/// user's browser, also when this server asks nobody to sign in, so its origin is checked first.
fn upload_denied(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    owner_only: bool,
) -> Option<Response> {
    if auth::should_reject_untrusted_origin(headers, &state.config) {
        let message = "Trusted request origin required.";
        return Some(error_response(StatusCode::FORBIDDEN, message, headers));
    }
    if !state.config.requires_auth() {
        return None;
    }
    let Some(session) = auth::authenticate_request(state, headers, query) else {
        return Some(unauthorized_response(headers));
    };
    let message = "Owner authorization is required for this operation.";
    (owner_only && session.role != "owner")
        .then(|| error_response(StatusCode::FORBIDDEN, message, headers))
}

/// TypeScript `isPlainUploadFileName`: one path segment.
fn is_plain_upload_name(name: &str) -> bool {
    (1..=255).contains(&name.encode_utf16().count())
        && name.trim() == name
        && !matches!(name, "." | "..")
        && !name.contains(['/', '\\', '\0'])
}

/// Writes an upload under the first free name (`a.pdf`, `a (1).pdf`, ...) and returns that name.
fn write_new_file(
    cwd: &Path,
    directory: &str,
    name: &str,
    body: &[u8],
) -> Result<String, (StatusCode, String)> {
    use std::io::Write;
    let path = Path::new(name);
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let ext = path
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default();
    let others = (1..1000).map(|index| format!("{stem} ({index}){ext}"));
    for candidate in std::iter::once(name.to_string()).chain(others) {
        let relative = match directory {
            "" => candidate,
            directory => format!("{directory}/{candidate}"),
        };
        let target = resolve_contained_path(cwd, &relative)
            .map_err(|message| (StatusCode::BAD_REQUEST, message.to_string()))?;
        let failed = |error: std::io::Error| {
            let message = format!("Failed to write uploaded file: {error}");
            (StatusCode::INTERNAL_SERVER_ERROR, message)
        };
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(failed)?;
        }
        let mut options = std::fs::OpenOptions::new();
        match options.write(true).create_new(true).open(&target) {
            Ok(mut file) => {
                file.write_all(body).map_err(|error| {
                    let _ = std::fs::remove_file(&target);
                    failed(error)
                })?;
                return Ok(relative);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(failed(error)),
        }
    }
    let message = format!("Too many files are already named like '{name}'.");
    Err((StatusCode::INTERNAL_SERVER_ERROR, message))
}

pub async fn post_workspace_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(denied) = upload_denied(&state, &headers, uri.query(), true) {
        return denied;
    }
    let param = |key: &str| params.get(key).map(String::as_str).unwrap_or_default();
    let cwd = param("cwd").trim().to_string();
    let name = param("name").to_string();
    if !Path::new(&cwd).is_absolute() || !is_plain_upload_name(&name) {
        let message = "Workspace upload metadata is invalid.";
        return error_response(StatusCode::BAD_REQUEST, message, &headers);
    }
    let own = cwd.clone();
    let denied = crate::client_access::http_access_denied(&state, &params, move |access| {
        access.may_use_path(&own)
    });
    if let Some(mut resp) = denied.await {
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }
    let directory = param("directory").trim().trim_matches('/').to_string();
    let size = body.len();
    let written = tokio::task::spawn_blocking(move || {
        write_new_file(Path::new(&cwd), &directory, &name, &body)
    });
    match written.await {
        Ok(Ok(relative)) => {
            let saved = json!({ "relativePath": relative, "sizeBytes": size });
            let mut resp = (StatusCode::CREATED, Json(saved)).into_response();
            attach_dev_cors_headers(&mut resp, &headers);
            resp
        }
        Ok(Err((status, message))) => error_response(status, &message, &headers),
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &error.to_string(),
            &headers,
        ),
    }
}

pub async fn get_workspace_download(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !is_authorized(&state, &headers, uri.query()) {
        return unauthorized_response(&headers);
    }
    let Some(cwd) = params.get("cwd").filter(|s| !s.trim().is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing cwd query parameter." })),
        )
            .into_response();
    };
    let Some(rel) = params.get("path").or_else(|| params.get("relativePath")) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing path query parameter." })),
        )
            .into_response();
    };
    let target = match resolve_contained_path(Path::new(cwd), rel) {
        Ok(p) => p,
        Err(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
        }
    };
    {
        let download_target = target.to_string_lossy().into_owned();
        if let Some(mut resp) =
            crate::client_access::http_access_denied(&state, &params, move |access| {
                access.may_download_path(&download_target)
            })
            .await
        {
            attach_dev_cors_headers(&mut resp, &headers);
            return resp;
        }
    }
    let sanitize_filename = |name: &str| -> String {
        name.chars()
            .map(|c| {
                if matches!(c, '"' | '\\' | '\r' | '\n' | '/') {
                    '_'
                } else {
                    c
                }
            })
            .collect()
    };
    if target.is_dir() {
        let dir_name = target
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("folder")
            .to_string();
        let zip_name = format!("{}.zip", sanitize_filename(&dir_name));
        let target_clone = target.clone();
        let dir_prefix = dir_name.clone();
        let zip_bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
            const MAX_ZIP_TOTAL_BYTES: usize = 256 * 1024 * 1024;
            let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
            let mut total_bytes: usize = 0;
            for entry in walkdir::WalkDir::new(&target_clone)
                .follow_links(false)
                .into_iter()
                .flatten()
            {
                let ft = entry.file_type();
                if ft.is_symlink() || !ft.is_file() {
                    continue;
                }
                let Ok(rel_path) = entry.path().strip_prefix(&target_clone) else {
                    continue;
                };
                if let Ok(data) = std::fs::read(entry.path()) {
                    total_bytes = total_bytes.saturating_add(data.len());
                    if total_bytes > MAX_ZIP_TOTAL_BYTES {
                        return Err("Archive exceeds 256 MiB download limit.".to_string());
                    }
                    let zip_entry_name = format!(
                        "{}/{}",
                        dir_prefix,
                        rel_path.to_string_lossy().replace('\\', "/")
                    );
                    entries.push((zip_entry_name, data));
                }
            }
            Ok(build_zip_archive(&entries))
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);

        return match zip_bytes {
            Ok(data) => {
                let mut resp = Response::new(Body::from(data));
                *resp.status_mut() = StatusCode::OK;
                resp.headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("application/zip"));
                resp.headers_mut()
                    .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
                resp.headers_mut().insert(
                    axum::http::header::ACCESS_CONTROL_EXPOSE_HEADERS,
                    HeaderValue::from_static("Content-Disposition"),
                );
                if let Ok(cd) = HeaderValue::from_str(&rfc5987_content_disposition(&zip_name)) {
                    resp.headers_mut().insert(CONTENT_DISPOSITION, cd);
                }
                attach_dev_cors_headers(&mut resp, &headers);
                resp
            }
            Err(msg) => {
                let mut resp =
                    (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": msg }))).into_response();
                attach_dev_cors_headers(&mut resp, &headers);
                resp
            }
        };
    }
    match tokio::fs::read(&target).await {
        Ok(bytes) => {
            let mime = mime_guess::from_path(&target).first_or_octet_stream();
            let file_name = target
                .file_name()
                .and_then(|s| s.to_str())
                .map(sanitize_filename)
                .unwrap_or_else(|| "download".to_string());
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = StatusCode::OK;
            if let Ok(hv) = HeaderValue::from_str(mime.as_ref()) {
                resp.headers_mut().insert(CONTENT_TYPE, hv);
            }
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            resp.headers_mut().insert(
                axum::http::header::ACCESS_CONTROL_EXPOSE_HEADERS,
                HeaderValue::from_static("Content-Disposition"),
            );
            if let Ok(cd) = HeaderValue::from_str(&rfc5987_content_disposition(&file_name)) {
                resp.headers_mut().insert(CONTENT_DISPOSITION, cd);
            }
            attach_dev_cors_headers(&mut resp, &headers);
            resp
        }
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "File not found." })),
        )
            .into_response(),
    }
}

pub async fn get_attachment(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<HashMap<String, String>>,
    axum::extract::Path(rel): axum::extract::Path<String>,
) -> Response {
    if !is_authorized(&state, &headers, uri.query()) {
        return unauthorized_response(&headers);
    }
    let lower_rel = rel.trim_start_matches('/').to_ascii_lowercase();
    if lower_rel.starts_with("objects/")
        || lower_rel.starts_with(".staging/")
        || lower_rel.starts_with("inline-visuals/")
    {
        let mut resp = (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Attachment not found." })),
        )
            .into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }
    let mut target = match resolve_contained_path(&state.config.attachments_dir, &rel) {
        Ok(p) => p,
        Err(msg) => {
            let mut resp = (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
            attach_dev_cors_headers(&mut resp, &headers);
            return resp;
        }
    };
    // On a shared server the attachment must belong to a thread of the caller's desktop
    // (TS http.ts attachments route).
    {
        let attachment = rel.replace('\\', "/").trim_start_matches('/').to_string();
        if let Some(mut resp) =
            crate::client_access::http_access_denied(&state, &params, move |access| {
                client_may_read_attachment(access, &attachment)
            })
            .await
        {
            attach_dev_cors_headers(&mut resp, &headers);
            return resp;
        }
    }
    if !target.is_file()
        && !rel.is_empty()
        && !rel.contains('/')
        && !rel.contains('\\')
        && !rel.contains("..")
    {
        let prefix = format!("{rel}.");
        if let Some(hex_part) = rel.strip_prefix("att_v2_") {
            if hex_part.len() >= 2 {
                let shard_dir = state
                    .config
                    .attachments_dir
                    .join("objects")
                    .join(&hex_part[..2]);
                if let Ok(rd) = std::fs::read_dir(&shard_dir) {
                    for entry in rd.flatten() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if (name == rel || name.starts_with(&prefix)) && entry.path().is_file() {
                            target = entry.path();
                            break;
                        }
                    }
                }
            }
        }
        if !target.is_file() {
            if let Ok(rd) = std::fs::read_dir(&state.config.attachments_dir) {
                for entry in rd.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name == rel || name.starts_with(&prefix) {
                        let candidate = entry.path();
                        if candidate.is_file() {
                            target = candidate;
                            break;
                        }
                    }
                }
            }
        }
    }
    match tokio::fs::read(&target).await {
        Ok(bytes) => {
            let mime = mime_guess::from_path(&target).first_or_octet_stream();
            let mime_str = mime.as_ref();
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = StatusCode::OK;
            if let Ok(hv) = HeaderValue::from_str(mime_str) {
                resp.headers_mut().insert(CONTENT_TYPE, hv);
            }
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
            resp.headers_mut().insert(
                axum::http::header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            resp.headers_mut().insert(
                axum::http::header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("sandbox; default-src 'none'; style-src 'unsafe-inline'"),
            );
            if matches!(
                mime_str,
                "text/html"
                    | "image/svg+xml"
                    | "application/xml"
                    | "text/xml"
                    | "application/javascript"
                    | "text/javascript"
            ) {
                let fname: String = target
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("attachment")
                    .chars()
                    .filter(|c| !matches!(c, '"' | '\\' | '\r' | '\n' | '\0'))
                    .collect();
                let safe_name = if fname.is_empty() {
                    "attachment".to_string()
                } else {
                    fname
                };
                if let Ok(cd) =
                    HeaderValue::from_str(&format!("attachment; filename=\"{safe_name}\""))
                {
                    resp.headers_mut().insert(CONTENT_DISPOSITION, cd);
                }
            }
            attach_dev_cors_headers(&mut resp, &headers);
            resp
        }
        Err(_) => {
            let mut resp = (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Attachment not found." })),
            )
                .into_response();
            attach_dev_cors_headers(&mut resp, &headers);
            resp
        }
    }
}

/// TS attachmentStore.ts `ATTACHMENT_ID_THREAD_SEGMENT_MAX_CHARS`.
const ATTACHMENT_ID_THREAD_SEGMENT_MAX_CHARS: usize = 80;

/// TS attachmentStore.ts `ATTACHMENT_ID_PATTERN`: `<thread segment>-<uuid>`.
static ATTACHMENT_ID_PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        "(?i)^([a-z0-9_]+(?:-[a-z0-9_]+)*)-([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$",
    )
    .expect("attachment id pattern")
});

/// TS attachmentStore.ts `toSafeThreadAttachmentSegment`.
fn safe_thread_attachment_segment(thread_id: &str) -> Option<String> {
    let lower = thread_id.trim().to_lowercase();
    let mut collapsed = String::with_capacity(lower.len());
    for ch in lower.chars() {
        let keep = ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-';
        let ch = if keep { ch } else { '-' };
        if ch == '-' && collapsed.ends_with('-') {
            continue;
        }
        collapsed.push(ch);
    }
    let trimmed = collapsed.trim_matches(|c| c == '-' || c == '_');
    // Every char left is ASCII, so byte slicing is char slicing.
    let sliced = &trimmed[..trimmed.len().min(ATTACHMENT_ID_THREAD_SEGMENT_MAX_CHARS)];
    let segment = sliced.trim_end_matches(['-', '_']);
    (!segment.is_empty()).then(|| segment.to_string())
}

/// TS attachmentStore.ts `parseThreadSegmentFromAttachmentId`.
fn parse_thread_segment_from_attachment_id(attachment_id: &str) -> Option<String> {
    if attachment_id.is_empty() || attachment_id.contains('/') || attachment_id.contains('.') {
        return None;
    }
    ATTACHMENT_ID_PATTERN
        .captures(attachment_id)
        .and_then(|caps| caps.get(1))
        .map(|segment| segment.as_str().to_lowercase())
}

/// Whether a client on a shared server may read the attachment at `relative_path`
/// (normalized, no leading slash). A claimed managed blob names its thread; an older file
/// is named `<thread segment>-<uuid>.<ext>` and must match a thread the client owns.
fn client_may_read_attachment(
    access: &crate::client_access::HttpAccess<'_>,
    relative_path: &str,
) -> bool {
    let is_id_lookup = !relative_path.contains('/') && !relative_path.contains('.');
    if is_id_lookup && relative_path.starts_with("att_v2_") {
        let owner_thread = access.state.db.as_ref().and_then(|db| {
            let db = db.lock().ok()?;
            db.get_managed_attachment(relative_path)
                .ok()
                .flatten()
                .filter(|row| row.state == "claimed")
                .map(|row| row.owner_thread_id)
        });
        if let Some(thread_id) = owner_thread {
            return access.may_use_thread(&thread_id);
        }
    }
    // TS strips the final `.<ext>` (`/\.[^.]+$/`) before parsing the id.
    let stem = match relative_path.rfind('.') {
        Some(idx) if idx + 1 < relative_path.len() => &relative_path[..idx],
        _ => relative_path,
    };
    let Some(segment) = parse_thread_segment_from_attachment_id(stem) else {
        return false;
    };
    access.model.threads.iter().any(|thread| {
        access.model.owns_thread(access.scope, &thread.id)
            && safe_thread_attachment_segment(&thread.id).as_deref() == Some(segment.as_str())
    })
}

pub(crate) fn normalize_local_preview_path(raw: &str) -> String {
    #[cfg(windows)]
    {
        // Normalize URL-style Windows paths like `/C:/Users/...` -> `C:/Users/...`
        let bytes = raw.as_bytes();
        if bytes.len() >= 4
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            return raw[1..].to_string();
        }
    }
    raw.to_string()
}

fn is_allowed_preview_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "svg"
            | "bmp"
            | "ico"
            | "avif"
            | "tif"
            | "tiff"
            | "mp4"
            | "webm"
            | "mov"
            | "mp3"
            | "wav"
            | "ogg"
            | "m4a"
            | "pdf"
            | "txt"
            | "md"
            | "json"
            | "csv"
            | "log"
    )
}

pub fn lookup_local_file_preview_grant(state: &AppState, grant_id: &str) -> Option<PathBuf> {
    let mut guard = state.local_file_preview_grants.lock().ok()?;
    let now = std::time::Instant::now();
    guard.retain(|_, (_, expires)| *expires > now);
    guard.get(grant_id).map(|(p, _)| p.clone())
}

pub async fn get_local_image(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !is_authorized(&state, &headers, uri.query()) {
        return unauthorized_response(&headers);
    }
    // The file may sit in a shared place (temp, generated images, a grant), but a workspace
    // `cwd` named must be this desktop's unless an allowlisted absolute path is served.
    {
        let requested = params
            .get("path")
            .map(|p| normalize_local_preview_path(p.trim()))
            .filter(|p| !p.is_empty());
        let image_cwd = params
            .get("cwd")
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty());
        if let Some(mut resp) =
            crate::client_access::http_access_denied(&state, &params, move |access| {
                if let Some(requested) = requested.as_deref() {
                    if Path::new(requested).is_absolute()
                        && access.may_create_preview_grant(requested)
                    {
                        return true;
                    }
                }
                match image_cwd.as_deref() {
                    Some(cwd) => access.may_use_path(cwd),
                    None => true,
                }
            })
            .await
        {
            attach_dev_cors_headers(&mut resp, &headers);
            return resp;
        }
    }
    let grant_path = params
        .get("grant")
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .and_then(|g| lookup_local_file_preview_grant(&state, g));

    let target = if let Some(granted) = grant_path {
        granted
    } else {
        let Some(raw_input) = params
            .get("path")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Missing path query parameter." })),
            )
                .into_response();
        };
        let raw_path = normalize_local_preview_path(raw_input);
        if let Some(cwd) = params
            .get("cwd")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            if Path::new(&raw_path).is_absolute() {
                let Ok(canon_root) = std::fs::canonicalize(cwd) else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "Workspace root does not exist." })),
                    )
                        .into_response();
                };
                let Ok(canon_file) = std::fs::canonicalize(&raw_path) else {
                    return (
                        StatusCode::NOT_FOUND,
                        Json(json!({ "error": "File not found." })),
                    )
                        .into_response();
                };
                if !canon_file.starts_with(&canon_root) {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(json!({ "error": "Path escapes workspace root." })),
                    )
                        .into_response();
                }
                canon_file
            } else {
                match resolve_contained_path(Path::new(cwd), &raw_path) {
                    Ok(p) => p,
                    Err(msg) => {
                        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg })))
                            .into_response()
                    }
                }
            }
        } else {
            let Ok(canon_file) = std::fs::canonicalize(&raw_path) else {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "File not found." })),
                )
                    .into_response();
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
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "Path is outside allowed preview roots." })),
                )
                    .into_response();
            }
            canon_file
        }
    };
    // ...and the resolved file must never belong to another client.
    {
        let resolved = target.to_string_lossy().into_owned();
        if let Some(mut resp) =
            crate::client_access::http_access_denied(&state, &params, move |access| {
                access.may_use_path(&resolved) || !access.owned_by_another_client(&resolved)
            })
            .await
        {
            attach_dev_cors_headers(&mut resp, &headers);
            return resp;
        }
    }

    if !params.contains_key("grant") && !is_allowed_preview_extension(&target) {
        let mut resp = (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "File extension is not allowed for local preview." })),
        )
            .into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }

    let force_download = params
        .get("download")
        .is_some_and(|v| matches!(v.as_str(), "1" | "true"));
    let apply_security_headers = |resp: &mut Response, mime_str: &str, target: &Path| {
        resp.headers_mut().insert(
            axum::http::header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
        if mime_str == "image/svg+xml" || mime_str == "text/html" {
            resp.headers_mut().insert(
                axum::http::header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("sandbox; default-src 'none'; style-src 'unsafe-inline'"),
            );
        }
        if force_download || mime_str == "text/html" {
            let fname = target
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file");
            if let Ok(cd) = HeaderValue::from_str(&rfc5987_content_disposition(fname)) {
                resp.headers_mut().insert(CONTENT_DISPOSITION, cd);
            }
        }
    };

    match tokio::fs::read(&target).await {
        Ok(bytes) => {
            let mime = mime_guess::from_path(&target).first_or_octet_stream();
            let mime_str = mime.as_ref();
            let total = bytes.len();
            if let Some(range_hdr) = headers.get("range").and_then(|v| v.to_str().ok()) {
                if let Some(spec) = range_hdr.strip_prefix("bytes=") {
                    if let Some((start_s, end_s)) = spec.split_once('-') {
                        let parsed_range = if start_s.trim().is_empty() {
                            // Suffix byte range: `bytes=-N`
                            end_s.trim().parse::<usize>().ok().and_then(|suffix| {
                                if suffix == 0 || total == 0 {
                                    None
                                } else {
                                    let s = total.saturating_sub(suffix);
                                    Some((s, total - 1))
                                }
                            })
                        } else if let Ok(start) = start_s.trim().parse::<usize>() {
                            let end = end_s
                                .trim()
                                .parse::<usize>()
                                .ok()
                                .map(|e| e.min(total.saturating_sub(1)))
                                .unwrap_or_else(|| total.saturating_sub(1));
                            if start <= end && start < total {
                                Some((start, end))
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        match parsed_range {
                            Some((start, end)) => {
                                let slice = bytes[start..=end].to_vec();
                                let mut resp = Response::new(Body::from(slice));
                                *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
                                if let Ok(hv) = HeaderValue::from_str(mime_str) {
                                    resp.headers_mut().insert(CONTENT_TYPE, hv);
                                }
                                resp.headers_mut().insert(
                                    axum::http::header::ACCEPT_RANGES,
                                    HeaderValue::from_static("bytes"),
                                );
                                if let Ok(cr) =
                                    HeaderValue::from_str(&format!("bytes {start}-{end}/{total}"))
                                {
                                    resp.headers_mut()
                                        .insert(axum::http::header::CONTENT_RANGE, cr);
                                }
                                apply_security_headers(&mut resp, mime_str, &target);
                                attach_dev_cors_headers(&mut resp, &headers);
                                return resp;
                            }
                            None => {
                                let mut resp = Response::new(Body::empty());
                                *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                                if let Ok(cr) = HeaderValue::from_str(&format!("bytes */{total}")) {
                                    resp.headers_mut()
                                        .insert(axum::http::header::CONTENT_RANGE, cr);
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
            if let Ok(hv) = HeaderValue::from_str(mime_str) {
                resp.headers_mut().insert(CONTENT_TYPE, hv);
            }
            resp.headers_mut().insert(
                axum::http::header::ACCEPT_RANGES,
                HeaderValue::from_static("bytes"),
            );
            apply_security_headers(&mut resp, mime_str, &target);
            attach_dev_cors_headers(&mut resp, &headers);
            resp
        }
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "File not found." })),
        )
            .into_response(),
    }
}

fn infer_extension_from_mime(mime: &str) -> &'static str {
    let base = mime
        .split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/png" => ".png",
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        "image/svg+xml" => ".svg",
        "image/bmp" => ".bmp",
        "image/avif" => ".avif",
        "application/pdf" => ".pdf",
        "application/json" => ".json",
        "text/plain" => ".txt",
        "text/markdown" => ".md",
        "text/csv" => ".csv",
        _ => "",
    }
}

pub async fn post_attachment_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(denied) = upload_denied(&state, &headers, uri.query(), false) {
        return denied;
    }
    let thread_id = params
        .get("threadId")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("thread");
    {
        let owner_thread = thread_id.to_string();
        if let Some(mut resp) =
            crate::client_access::http_access_denied(&state, &params, move |access| {
                access.may_use_thread(&owner_thread)
            })
            .await
        {
            attach_dev_cors_headers(&mut resp, &headers);
            return resp;
        }
    }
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
                .unwrap_or_else(|| {
                    mime_guess::from_path(raw_name)
                        .first_or_octet_stream()
                        .to_string()
                })
        });
    let kind = params
        .get("type")
        .map(|s| s.trim())
        .filter(|s| matches!(*s, "image" | "file"))
        .unwrap_or_else(|| {
            if mime_type.starts_with("image/") {
                "image"
            } else {
                "file"
            }
        });
    if body.is_empty() {
        let mut resp = (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "Attachment body is empty." })),
        )
            .into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }
    let max_bytes = if kind == "image" {
        10 * 1024 * 1024
    } else {
        25 * 1024 * 1024
    };
    if body.len() > max_bytes {
        let mut resp = (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "Attachment exceeds size limit." })),
        )
            .into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }
    // Check per-thread and global attachment quotas via `managed_attachment_blobs` (HTTP 507).
    let upload_len = body.len() as i64;
    if let Some(db_mutex) = &state.db {
        if let Ok(db) = db_mutex.lock() {
            let thread_used = db
                .sum_reserved_attachment_bytes(Some(thread_id))
                .unwrap_or(0);
            let global_used = db.sum_reserved_attachment_bytes(None).unwrap_or(0);
            if thread_used + upload_len > MAX_ATTACHMENT_THREAD_BYTES
                || global_used + upload_len > MAX_ATTACHMENT_GLOBAL_BYTES
            {
                let mut resp = (
                    StatusCode::INSUFFICIENT_STORAGE,
                    Json(json!({ "error": "Attachment storage quota exceeded." })),
                )
                    .into_response();
                attach_dev_cors_headers(&mut resp, &headers);
                return resp;
            }
        }
    }

    let hex_id = uuid::Uuid::new_v4().simple().to_string();
    let id = format!("att_v2_{hex_id}");
    let shard = &hex_id[..2];
    let ext = Path::new(raw_name)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.len() <= 16 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_else(|| infer_extension_from_mime(&mime_type).to_string());
    let file_name = format!("{id}{ext}");
    let relative_path = format!("objects/{shard}/{file_name}");
    let shard_dir = state.config.attachments_dir.join("objects").join(shard);
    let staging_dir = state.config.attachments_dir.join(".staging");
    let _ = std::fs::create_dir_all(&shard_dir);
    let _ = std::fs::create_dir_all(&staging_dir);
    let stage_path = staging_dir.join(format!("{id}.part"));
    let target = shard_dir.join(&file_name);

    let staging_expires_at = (chrono::Utc::now() + chrono::Duration::hours(24))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let owner_id = auth::authenticate_request(&state, &headers, uri.query())
        .map(|s| s.session_id)
        .unwrap_or_else(|| "local".to_string());
    let safe_orig_name: String = raw_name.chars().take(255).collect();
    let safe_mime: String = mime_type.chars().take(100).collect();

    if let Some(db_mutex) = &state.db {
        if let Ok(db) = db_mutex.lock() {
            let _ = db.reserve_managed_attachment(
                &id,
                thread_id,
                "session",
                &owner_id,
                kind,
                if safe_orig_name.is_empty() {
                    "attachment"
                } else {
                    &safe_orig_name
                },
                if safe_mime.is_empty() {
                    "application/octet-stream"
                } else {
                    &safe_mime
                },
                upload_len,
                &relative_path,
                &staging_expires_at,
            );
        }
    }

    // Write via `.staging/<id>.part` then atomically rename into `objects/<2hex>/<id><ext>`.
    if let Err(err) = tokio::fs::write(&stage_path, &body).await {
        let _ = tokio::fs::remove_file(&stage_path).await;
        let mut resp = (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to stage attachment: {err}") })),
        )
            .into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }
    if let Err(err) = tokio::fs::rename(&stage_path, &target).await {
        let _ = tokio::fs::remove_file(&stage_path).await;
        let mut resp = (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to commit attachment: {err}") })),
        )
            .into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }

    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(&body);
    let sha_hex = hex::encode(hasher.finalize());
    if let Some(db_mutex) = &state.db {
        if let Ok(db) = db_mutex.lock() {
            let _ = db.finalize_managed_attachment(&id, upload_len, &sha_hex, &staging_expires_at);
        }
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
    uri: axum::http::Uri,
    body: axum::body::Bytes,
) -> Response {
    if let Some(denied) = upload_denied(&state, &headers, uri.query(), false) {
        return denied;
    }
    if body.len() > MAX_CANCEL_BODY_BYTES {
        let mut resp = (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "Cancel payload exceeds 16 KiB limit." })),
        )
            .into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }
    let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&body) else {
        let mut resp = (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid JSON body." })),
        )
            .into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    };
    let id = parsed
        .get("id")
        .or_else(|| parsed.get("attachmentId"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        let mut resp = (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid attachment id." })),
        )
            .into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }

    // Check managed_attachment_blobs first for exact 404/409 lifecycle semantics.
    if let Some(db_mutex) = &state.db {
        if let Ok(db) = db_mutex.lock() {
            if let Ok(Some(row)) = db.get_managed_attachment(id) {
                if row.state == "claimed" {
                    let mut resp = (
                        StatusCode::CONFLICT,
                        Json(
                            json!({ "error": "Attachment has already been claimed by a message." }),
                        ),
                    )
                        .into_response();
                    attach_dev_cors_headers(&mut resp, &headers);
                    return resp;
                }
                let _ = db.mark_managed_attachment_deleted(id, "cancelled-by-client");
                let blob_path = state.config.attachments_dir.join(&row.relative_path);
                let _ = std::fs::remove_file(&blob_path);
                let mut resp = Json(json!({ "cancelled": true })).into_response();
                attach_dev_cors_headers(&mut resp, &headers);
                return resp;
            }
        }
    }

    // Legacy flat attachment fallback
    let mut cancelled = false;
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
    if !cancelled {
        let mut resp = (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Attachment not found." })),
        )
            .into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }
    let mut resp = Json(json!({ "cancelled": true })).into_response();
    attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn post_desktop_shutdown(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let Ok(expected) = std::env::var("SAINT_DESKTOP_SHUTDOWN_TOKEN") else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Not Found" }))).into_response();
    };
    if expected.trim().is_empty() {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Not Found" }))).into_response();
    }
    let provided = auth::parse_bearer(&headers).unwrap_or_default();
    if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Unauthorized" })),
        )
            .into_response();
    }
    state.quit.notify_one();
    (StatusCode::ACCEPTED, Json(json!({ "accepted": true }))).into_response()
}

pub async fn serve_static_or_spa(state: &AppState, path: &str, headers: &HeaderMap) -> Response {
    if path.starts_with("/api/") || path == "/api" || path.starts_with("/ws/") || path == "/ws" {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "not_found", "path": path })),
        )
            .into_response();
    }
    let static_dir = &state.config.static_dir;
    if !static_dir.is_dir() {
        if let Ok(dev_url) = std::env::var("VITE_DEV_SERVER_URL") {
            let trimmed_dev = dev_url.trim().trim_end_matches('/');
            if !trimmed_dev.is_empty() {
                let target = format!("{trimmed_dev}{path}");
                if let Ok(hv) = HeaderValue::from_str(&target) {
                    let mut resp = Response::new(Body::empty());
                    *resp.status_mut() = StatusCode::FOUND;
                    resp.headers_mut().insert(axum::http::header::LOCATION, hv);
                    return resp;
                }
            }
        }
        return (
            StatusCode::SERVICE_UNAVAILABLE,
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
        if accepts_encoding(accept_enc, "br") && br_path.is_file() {
            (br_path, Some("br"))
        } else if accepts_encoding(accept_enc, "gzip") && gz_path.is_file() {
            (gz_path, Some("gzip"))
        } else {
            (candidate.clone(), None)
        }
    };

    let cache_ctrl = if is_hashed_asset {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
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
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static(cache_ctrl));
            if content_encoding.is_some() {
                resp.headers_mut()
                    .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
            }
            return resp;
        }
    }

    match tokio::fs::read(&serve_path).await {
        Ok(bytes) => {
            let mime_str = if candidate
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("webmanifest"))
            {
                "application/manifest+json".to_string()
            } else {
                mime_guess::from_path(&candidate)
                    .first_or_octet_stream()
                    .to_string()
            };
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = StatusCode::OK;
            if let Ok(hv) = HeaderValue::from_str(&mime_str) {
                resp.headers_mut().insert(CONTENT_TYPE, hv);
            }
            if let Some(enc) = content_encoding {
                resp.headers_mut()
                    .insert(CONTENT_ENCODING, HeaderValue::from_static(enc));
                resp.headers_mut()
                    .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
            }
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static(cache_ctrl));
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

pub async fn get_html_preview(
    State(state): State<Arc<AppState>>,
    _headers: HeaderMap,
    axum::extract::Path(rel): axum::extract::Path<String>,
) -> Response {
    let trimmed = rel.trim_start_matches('/');
    let (grant_id, sub_path) = match trimmed.split_once('/') {
        Some((g, rest)) => (g, rest),
        None => (trimmed, ""),
    };
    let grant_entry = state
        .html_preview_grants
        .lock()
        .ok()
        .and_then(|g| g.get(grant_id).cloned());
    let Some((root_dir, default_file)) = grant_entry else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "HTML preview grant not found or expired." })),
        )
            .into_response();
    };
    let rel_target = if sub_path.is_empty() {
        default_file.as_str()
    } else {
        sub_path
    };
    if rel_target
        .split(['/', '\\'])
        .any(|seg| seg.starts_with('.'))
    {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Preview file not found." })),
        )
            .into_response();
    }
    let target = match resolve_contained_path(&root_dir, rel_target) {
        Ok(p) => p,
        Err(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
        }
    };
    match tokio::fs::read(&target).await {
        Ok(bytes) => {
            let mime = mime_guess::from_path(&target).first_or_octet_stream();
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = StatusCode::OK;
            if let Ok(hv) = HeaderValue::from_str(mime.as_ref()) {
                resp.headers_mut().insert(CONTENT_TYPE, hv);
            }
            resp.headers_mut().insert(
                axum::http::header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(
                    "sandbox allow-scripts allow-forms allow-popups allow-modals allow-downloads",
                ),
            );
            resp.headers_mut().insert(
                axum::http::header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            resp.headers_mut().insert(
                axum::http::header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            );
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
            resp
        }
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Preview file not found." })),
        )
            .into_response(),
    }
}

pub async fn get_project_favicon(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !is_authorized(&state, &headers, uri.query()) {
        return unauthorized_response(&headers);
    }
    let Some(cwd) = params
        .get("cwd")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return StatusCode::NO_CONTENT.into_response();
    };
    {
        let favicon_cwd = cwd.to_string();
        if let Some(mut resp) =
            crate::client_access::http_access_denied(&state, &params, move |access| {
                access.may_use_path(&favicon_cwd)
            })
            .await
        {
            attach_dev_cors_headers(&mut resp, &headers);
            return resp;
        }
    }
    let root = Path::new(cwd);
    let candidates = [
        "favicon.svg",
        "favicon.ico",
        "favicon.png",
        "public/favicon.svg",
        "public/favicon.ico",
        "public/favicon.png",
        "apps/web/public/favicon.svg",
        "apps/web/public/favicon.ico",
        "apps/web/public/favicon.png",
        "app/favicon.ico",
        "app/icon.svg",
        "app/icon.png",
        "src/app/favicon.ico",
        "src/app/icon.svg",
        "static/favicon.png",
        "static/favicon.ico",
    ];
    for rel in candidates {
        if let Ok(path) = resolve_contained_path(root, rel) {
            if let Ok(bytes) = tokio::fs::read(&path).await {
                let mime = mime_guess::from_path(&path).first_or_octet_stream();
                let mut resp = Response::new(Body::from(bytes));
                *resp.status_mut() = StatusCode::OK;
                if let Ok(hv) = HeaderValue::from_str(mime.as_ref()) {
                    resp.headers_mut().insert(CONTENT_TYPE, hv);
                }
                resp.headers_mut().insert(
                    CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=300"),
                );
                attach_dev_cors_headers(&mut resp, &headers);
                return resp;
            }
        }
    }
    let mut resp = StatusCode::NO_CONTENT.into_response();
    attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn get_site_favicon(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !is_authorized(&state, &headers, uri.query()) {
        return unauthorized_response(&headers);
    }
    let Some(raw_input) = params
        .get("domain")
        .or_else(|| params.get("url"))
        .or_else(|| params.get("origin"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    };
    let normalized_url = if raw_input.contains("://") {
        raw_input.to_string()
    } else {
        format!("https://{raw_input}")
    };
    let Ok(parsed) = reqwest::Url::parse(&normalized_url) else {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return StatusCode::NO_CONTENT.into_response();
    }
    let Some(host) = parsed.host_str() else {
        return StatusCode::NO_CONTENT.into_response();
    };
    // SSRF guard: never fetch loopback or private link-local hosts via site-favicon proxy.
    if crate::config::is_loopback_host(host)
        || host.starts_with("10.")
        || host.starts_with("192.168.")
        || host.starts_with("169.254.")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return StatusCode::NO_CONTENT.into_response();
    }
    let favicon_url = format!("{}/favicon.ico", parsed.origin().ascii_serialization());
    let Ok(fetched) = state
        .http_client
        .get(&favicon_url)
        .timeout(std::time::Duration::from_secs(3))
        .send()
        .await
    else {
        return StatusCode::NO_CONTENT.into_response();
    };
    if !fetched.status().is_success() {
        return StatusCode::NO_CONTENT.into_response();
    }
    let content_type = fetched
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("image/x-icon")
        .to_string();
    let Ok(bytes) = fetched.bytes().await else {
        return StatusCode::NO_CONTENT.into_response();
    };
    if bytes.is_empty() || bytes.len() > 512 * 1024 {
        return StatusCode::NO_CONTENT.into_response();
    }
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    if let Ok(hv) = HeaderValue::from_str(&content_type) {
        resp.headers_mut().insert(CONTENT_TYPE, hv);
    }
    resp.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn post_library_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(denied) = upload_denied(&state, &headers, uri.query(), true) {
        return denied;
    }
    let param = |key: &str| params.get(key).map(String::as_str).unwrap_or_default();
    let (project_id, name) = (param("projectId").trim().to_string(), param("name"));
    if project_id.is_empty() || name.is_empty() {
        let message = "Library upload metadata is invalid.";
        return error_response(StatusCode::BAD_REQUEST, message, &headers);
    }
    let own = project_id.clone();
    let denied = crate::client_access::http_access_denied(&state, &params, move |access| {
        access.may_use_project(&own)
    });
    if let Some(mut resp) = denied.await {
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }
    let directory = param("relativePath").trim();
    match crate::project_agent::library_upload(&state, &project_id, directory, name, &body).await {
        Ok(entry) => {
            let mut resp = (StatusCode::CREATED, Json(entry)).into_response();
            attach_dev_cors_headers(&mut resp, &headers);
            resp
        }
        Err(error) => {
            let status = match error.code.as_deref() {
                Some("FORBIDDEN") => StatusCode::FORBIDDEN,
                Some("NOT_FOUND") => StatusCode::NOT_FOUND,
                Some("CONFLICT") => StatusCode::CONFLICT,
                Some(_) => StatusCode::BAD_REQUEST,
                None => StatusCode::INTERNAL_SERVER_ERROR,
            };
            error_response(status, &error.message, &headers)
        }
    }
}

pub async fn get_thread_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !is_authorized(&state, &headers, uri.query()) {
        return unauthorized_response(&headers);
    }
    let Some(thread_id) = params
        .get("threadId")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing threadId query parameter." })),
        )
            .into_response();
    };
    {
        let export_thread = thread_id.to_string();
        if let Some(mut resp) =
            crate::client_access::http_access_denied(&state, &params, move |access| {
                access.may_use_thread(&export_thread)
            })
            .await
        {
            attach_dev_cors_headers(&mut resp, &headers);
            return resp;
        }
    }
    if state.turn_runtime.has_active_turn(thread_id).await {
        let mut resp = (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "Cannot export thread while an active turn is still running.",
                "reason": "active-turn",
            })),
        )
            .into_response();
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }
    let format = params.get("format").map(String::as_str).unwrap_or("zip");
    let thread_opt = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.get_thread_json(thread_id).ok().flatten());
    let Some(thread) = thread_opt else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Thread not found." })),
        )
            .into_response();
    };
    if format == "json" {
        let mut resp = Json(thread).into_response();
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }
    let title = thread["title"].as_str().unwrap_or("Thread");
    let mut md = format!("# {title}\n\n");
    let mut attachment_ids: Vec<(String, String)> = Vec::new();
    if let Some(msgs) = thread["messages"].as_array() {
        for msg in msgs {
            let role = msg["role"].as_str().unwrap_or("user");
            let text = msg["text"].as_str().unwrap_or("");
            md.push_str(&format!("## {}\n\n{}\n\n", role.to_uppercase(), text));
            if let Some(atts) = msg["attachments"].as_array() {
                for a in atts {
                    if let Some(id) = a["id"].as_str() {
                        let name = a["name"].as_str().unwrap_or(id).to_string();
                        attachment_ids.push((id.to_string(), name));
                    }
                }
            }
        }
    }
    if format == "markdown" || format == "md" {
        let mut resp = Response::new(Body::from(md));
        *resp.status_mut() = StatusCode::OK;
        resp.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/markdown; charset=utf-8"),
        );
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp.headers_mut().insert(
            axum::http::header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("Content-Disposition"),
        );
        if let Ok(cd) = HeaderValue::from_str(&rfc5987_content_disposition("thread-export.md")) {
            resp.headers_mut().insert(CONTENT_DISPOSITION, cd);
        }
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }

    // Pure-Rust ZIP archive containing `thread.json`, `transcript.md`, and attachments.
    let mut entries: Vec<(String, Vec<u8>)> = vec![
        ("transcript.md".to_string(), md.into_bytes()),
        (
            "thread.json".to_string(),
            serde_json::to_vec_pretty(&thread).unwrap_or_default(),
        ),
    ];
    for (att_id, att_name) in attachment_ids {
        let mut found: Option<PathBuf> = None;
        if let Some(hex_part) = att_id.strip_prefix("att_v2_") {
            if hex_part.len() >= 2 {
                let shard_dir = state
                    .config
                    .attachments_dir
                    .join("objects")
                    .join(&hex_part[..2]);
                if let Ok(rd) = std::fs::read_dir(&shard_dir) {
                    for entry in rd.flatten() {
                        let n = entry.file_name().to_string_lossy().to_string();
                        if (n == att_id || n.starts_with(&format!("{att_id}.")))
                            && entry.path().is_file()
                        {
                            found = Some(entry.path());
                            break;
                        }
                    }
                }
            }
        }
        if let Some(p) = found {
            if let Ok(bytes) = std::fs::read(&p) {
                let safe_name = att_name.replace(['/', '\\', '\0'], "_");
                entries.push((format!("attachments/{att_id}-{safe_name}"), bytes));
            }
        }
    }
    let zip_data = build_zip_archive(&entries);
    let safe_title: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    let zip_name = format!(
        "{}.zip",
        if safe_title.trim_matches('-').is_empty() {
            "thread-export"
        } else {
            safe_title.trim_matches('-')
        }
    );
    let mut resp = Response::new(Body::from(zip_data));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut().insert(
        axum::http::header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Content-Disposition"),
    );
    if let Ok(cd) = HeaderValue::from_str(&rfc5987_content_disposition(&zip_name)) {
        resp.headers_mut().insert(CONTENT_DISPOSITION, cd);
    }
    attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn get_editor_icon(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !is_authorized(&state, &headers, uri.query()) {
        return unauthorized_response(&headers);
    }
    let home = &state.config.home_dir;
    let mut resp = match params.get("id").filter(|id| !id.is_empty()) {
        None => (StatusCode::BAD_REQUEST, "Missing id parameter").into_response(),
        Some(id) => match crate::editors::icons::find(id, home).await {
            None => (StatusCode::NOT_FOUND, "Not Found").into_response(),
            Some(icon) => (
                [
                    (CONTENT_TYPE, icon.content_type),
                    (CACHE_CONTROL, "public, max-age=86400"),
                ],
                icon.bytes,
            )
                .into_response(),
        },
    };
    attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn post_voice_transcribe(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(denied) = upload_denied(&state, &headers, uri.query(), false) {
        return denied;
    }
    let param = |key: &str| params.get(key).map(|value| value.trim()).unwrap_or_default();
    let count = |key: &str| param(key).parse::<u64>().ok();
    let (cwd, thread_id) = (param("cwd").to_string(), param("threadId").to_string());
    let (Some(rate), Some(duration), false) =
        (count("sampleRateHz"), count("durationMs"), cwd.is_empty())
    else {
        let message = "Voice transcription metadata is invalid.";
        return error_response(StatusCode::BAD_REQUEST, message, &headers);
    };
    let clip = json!({
        "provider": param("provider"),
        "providerInstanceId": param("providerInstanceId"),
        "cwd": cwd,
        "mimeType": param("mimeType"),
        "sampleRateHz": rate,
        "durationMs": duration,
        "audioBase64": base64::engine::general_purpose::STANDARD.encode(&body),
    });
    let denied = crate::client_access::http_access_denied(&state, &params, move |access| {
        access.may_use_path(&cwd) && (thread_id.is_empty() || access.may_use_thread(&thread_id))
    });
    if let Some(mut resp) = denied.await {
        attach_dev_cors_headers(&mut resp, &headers);
        return resp;
    }
    match crate::rpc::server_and_provider::transcribe_voice(&state, &clip).await {
        Ok(text) => {
            let mut resp = Json(text).into_response();
            attach_dev_cors_headers(&mut resp, &headers);
            resp
        }
        Err(error) => {
            use crate::voice_transcription::VOICE_UPLOAD_CAPACITY_ERROR_MESSAGE;
            let status = if error.message == VOICE_UPLOAD_CAPACITY_ERROR_MESSAGE {
                StatusCode::TOO_MANY_REQUESTS
            } else if error.code.as_deref() == Some("INVALID_INPUT") {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            error_response(status, &error.message, &headers)
        }
    }
}

#[cfg(test)]
mod upload_tests {
    use super::*;

    async fn upload(state: &Arc<AppState>, cwd: &Path, name: &str, origin: &str) -> StatusCode {
        let mut headers = HeaderMap::new();
        headers.insert(ORIGIN, HeaderValue::from_str(origin).unwrap());
        let cwd = cwd.to_string_lossy().into_owned();
        let params = [("cwd", cwd.as_str()), ("name", name)];
        let params = params.map(|(key, value)| (key.to_string(), value.to_string()));
        let query = Query(HashMap::from(params));
        let uri = axum::http::Uri::from_static("/api/workspace/upload");
        let body = axum::body::Bytes::from_static(b"new");
        let state = State(state.clone());
        let resp = post_workspace_upload(state, headers, uri, query, body).await;
        resp.status()
    }

    #[tokio::test]
    async fn an_upload_needs_this_app_and_never_replaces_a_file() {
        let state = Arc::new(AppState::with_db(None, None));
        let dir = std::env::temp_dir().join(format!("saint-upload-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "old").unwrap();
        let app = "http://localhost:3773";
        for origin in ["https://evil.example", "null"] {
            let status = upload(&state, &dir, "a.txt", origin).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{origin}");
        }
        for name in ["", "..", "sub/a.txt", "sub\\a.txt", " a.txt"] {
            let status = upload(&state, &dir, name, app).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(upload(&state, &dir, "a.txt", app).await, StatusCode::CREATED);
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"old");
        assert_eq!(std::fs::read(dir.join("a (1).txt")).unwrap(), b"new");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod attachment_access_tests {
    use std::{collections::HashMap, path::PathBuf, sync::Arc};

    use axum::{
        extract::{Path, Query, State},
        http::{HeaderMap, StatusCode, Uri},
    };
    use serde_json::{json, Value};
    use uuid::Uuid;

    use super::*;
    use crate::rpc::orchestration::dispatch_command_scoped;

    const CLIENT_A: &str = "desktop-a-1a2b3c4d";
    const CLIENT_B: &str = "desktop-b-5e6f7a8b";
    const UUID_A: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
    const UUID_B: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";
    const MANAGED_B: &str = "att_v2_ab12cd34ef56";

    struct Fixture {
        state: Arc<AppState>,
        base: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    async fn create_project(state: &Arc<AppState>, scope: &str, id: &str, root: &str) {
        dispatch_command_scoped(
            state.clone(),
            json!({
                "type": "project.create",
                "commandId": format!("cmd-{id}"),
                "projectId": id,
                "title": id,
                "workspaceRoot": root,
                "createdAt": "2026-01-01T00:00:00.000Z",
            }),
            Some(scope),
        )
        .await
        .expect("project.create");
    }

    async fn create_thread(state: &Arc<AppState>, scope: &str, id: &str, project: &str) {
        dispatch_command_scoped(
            state.clone(),
            json!({
                "type": "thread.create",
                "commandId": format!("cmd-{id}"),
                "threadId": id,
                "projectId": project,
                "title": id,
                "modelSelection": { "provider": "codex", "model": "gpt-5.4" },
                "runtimeMode": "full-access",
                "interactionMode": "default",
                "branch": null,
                "worktreePath": null,
                "createdAt": "2026-01-01T00:00:00.000Z",
            }),
            Some(scope),
        )
        .await
        .expect("thread.create");
    }

    /// Two desktops, each with a project and a thread, a legacy attachment per thread and a
    /// claimed managed blob on desktop B's thread.
    async fn fixture(scoped: bool) -> Fixture {
        let base = std::env::temp_dir().join(format!("saint-attachment-access-{}", Uuid::new_v4()));
        let attachments = base.join("attachments");
        std::fs::create_dir_all(attachments.join("objects").join("ab")).unwrap();
        let mut state = AppState::with_db(None, None);
        let mut config = (*state.config).clone();
        // Ownership is recorded only by a client-scoped server; flip it afterwards for the
        // unscoped case.
        config.client_scoped = true;
        config.attachments_dir = attachments.clone();
        config.worktrees_dir = base.join("worktrees");
        state.config = Arc::new(config);
        let state = Arc::new(state);
        for (scope, project, thread) in [
            (CLIENT_A, "proj-a", "Thread-A"),
            (CLIENT_B, "proj-b", "thread-b"),
        ] {
            let root = base.join(project);
            std::fs::create_dir_all(&root).unwrap();
            create_project(&state, scope, project, &root.to_string_lossy()).await;
            create_thread(&state, scope, thread, project).await;
        }
        std::fs::write(attachments.join(format!("thread-a-{UUID_A}.png")), b"a").unwrap();
        std::fs::write(attachments.join(format!("thread-b-{UUID_B}.png")), b"b").unwrap();
        let managed_rel = format!("objects/ab/{MANAGED_B}.png");
        std::fs::write(attachments.join(&managed_rel), b"m").unwrap();
        {
            let db = state.db.as_ref().expect("db").lock().unwrap();
            db.reserve_managed_attachment(
                MANAGED_B,
                "thread-b",
                "client",
                CLIENT_B,
                "image",
                "m.png",
                "image/png",
                1,
                &managed_rel,
                "2099-01-01T00:00:00.000Z",
            )
            .unwrap();
            assert!(db
                .finalize_managed_attachment(MANAGED_B, 1, &"0".repeat(64), "2099-01-01T00:00:00.000Z")
                .unwrap());
            assert_eq!(
                db.claim_managed_attachments(&[MANAGED_B.to_string()], "cmd-m", "msg-m")
                    .unwrap(),
                1
            );
        }
        let state = if scoped {
            state
        } else {
            let mut unscoped = (*state).clone();
            let mut config = (*unscoped.config).clone();
            config.client_scoped = false;
            unscoped.config = Arc::new(config);
            Arc::new(unscoped)
        };
        Fixture { state, base }
    }

    async fn fetch(fx: &Fixture, rel: &str, client: Option<&str>) -> (StatusCode, Value) {
        let mut params = HashMap::new();
        if let Some(client) = client {
            params.insert("client".to_string(), client.to_string());
        }
        let resp = get_attachment(
            State(fx.state.clone()),
            HeaderMap::new(),
            Uri::from_static("/api/attachments/x"),
            Query(params),
            Path(rel.to_string()),
        )
        .await;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, body)
    }

    #[test]
    fn thread_segments_match_ts() {
        assert_eq!(
            safe_thread_attachment_segment("  Thread A!!b__ ").as_deref(),
            Some("thread-a-b")
        );
        assert_eq!(safe_thread_attachment_segment("--__--"), None);
        let long = "x".repeat(79) + "-yz";
        assert_eq!(
            safe_thread_attachment_segment(&long).as_deref(),
            Some("x".repeat(79).as_str())
        );
        assert_eq!(
            parse_thread_segment_from_attachment_id(&format!("Thread-A-{UUID_A}")).as_deref(),
            Some("thread-a")
        );
        assert_eq!(parse_thread_segment_from_attachment_id(MANAGED_B), None);
        assert_eq!(
            parse_thread_segment_from_attachment_id(&format!("a/thread-a-{UUID_A}")),
            None
        );
    }

    #[tokio::test]
    async fn scoped_server_refuses_attachments_of_other_clients_threads() {
        let fx = fixture(true).await;
        let denied = json!({ "error": "That item does not belong to this computer." });

        let own = fetch(&fx, &format!("thread-a-{UUID_A}.png"), Some(CLIENT_A)).await;
        assert_eq!(own, (StatusCode::OK, Value::String("a".to_string())));

        let other = fetch(&fx, &format!("thread-b-{UUID_B}.png"), Some(CLIENT_A)).await;
        assert_eq!(other, (StatusCode::FORBIDDEN, denied.clone()));

        let managed_other = fetch(&fx, MANAGED_B, Some(CLIENT_A)).await;
        assert_eq!(managed_other, (StatusCode::FORBIDDEN, denied.clone()));
        let managed_own = fetch(&fx, MANAGED_B, Some(CLIENT_B)).await;
        assert_eq!(managed_own, (StatusCode::OK, Value::String("m".to_string())));

        let no_client = fetch(&fx, &format!("thread-a-{UUID_A}.png"), None).await;
        assert_eq!(no_client, (StatusCode::FORBIDDEN, denied.clone()));

        let unknown = fetch(&fx, &format!("nobody-{UUID_A}.png"), Some(CLIENT_A)).await;
        assert_eq!(unknown, (StatusCode::FORBIDDEN, denied));
    }

    #[tokio::test]
    async fn unscoped_server_serves_every_attachment() {
        let fx = fixture(false).await;
        for (rel, client, body) in [
            (format!("thread-b-{UUID_B}.png"), Some(CLIENT_A), "b"),
            (format!("thread-a-{UUID_A}.png"), None, "a"),
            (MANAGED_B.to_string(), Some(CLIENT_A), "m"),
        ] {
            assert_eq!(
                fetch(&fx, &rel, client).await,
                (StatusCode::OK, Value::String(body.to_string())),
                "{rel}"
            );
        }
        let missing = fetch(&fx, &format!("nobody-{UUID_A}.png"), Some(CLIENT_A)).await;
        assert_eq!(missing.0, StatusCode::NOT_FOUND);
    }
}
