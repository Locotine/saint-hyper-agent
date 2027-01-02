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
    body::Body,
    extract::{Query, State},
    http::{
        header::{
            ACCEPT_ENCODING, ACCEPT_RANGES, ACCESS_CONTROL_ALLOW_CREDENTIALS,
            ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
            ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_ENCODING,
            CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_NONE_MATCH, ORIGIN, RANGE, VARY,
        },
        HeaderMap, HeaderValue, StatusCode,
    },
    response::{IntoResponse, Response},
    Json,
};
use base64::Engine as _;
use serde_json::{json, Value};

use crate::{
    auth,
    file_response::{content_disposition, Content},
    rpc::server_and_provider::load_settings,
    AppState,
};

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

/// TypeScript `PROVIDER_SEND_TURN_MAX_FILE_BYTES`. A provider gets the path of the file, not its bytes.
pub(crate) const MAX_ATTACHMENT_FILE_BYTES: usize = 256 * 1024 * 1024;
const MAX_ATTACHMENT_THREAD_BYTES: i64 = 1024 * 1024 * 1024;
const MAX_ATTACHMENT_GLOBAL_BYTES: i64 = 2 * 1024 * 1024 * 1024;
const MAX_CANCEL_BODY_BYTES: usize = 16 * 1024;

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
    refuse_uncontained(relative)?;
    let rel_path = Path::new(relative);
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

/// The entry `relative` itself, as [`resolve_contained_path`] finds the folder it is in. A link is
/// not followed, so an action on it does not reach what it points to.
pub fn resolve_contained_entry(root: &Path, relative: &str) -> Result<PathBuf, &'static str> {
    refuse_uncontained(relative)?;
    let path = Path::new(relative);
    let name = path.file_name().ok_or("Invalid path.")?;
    let folder = match path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        Some(parent) => resolve_contained_path(root, &parent.to_string_lossy())?,
        None => std::fs::canonicalize(root).map_err(|_| "Workspace root does not exist.")?,
    };
    Ok(folder.join(name))
}

/// Refuses a path that is empty, absolute or goes up.
fn refuse_uncontained(relative: &str) -> Result<(), &'static str> {
    if relative.is_empty() || relative.contains('\0') {
        return Err("Invalid path.");
    }
    let path = Path::new(relative);
    if path.is_absolute() {
        return Err("Absolute path is not allowed.");
    }
    let goes_up = |part| matches!(part, std::path::Component::ParentDir);
    if path.components().any(goes_up) {
        return Err("Path traversal is not allowed.");
    }
    Ok(())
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

fn untrusted_host_response(headers: &HeaderMap) -> Response {
    let mut resp = (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": "Untrusted Host header." })),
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

pub const MAX_TERMINAL_IMAGE_BYTES: usize = 10 * 1024 * 1024;

/// Keeps a picture that was pasted or dropped into a terminal, and answers with its path here.
pub async fn post_terminal_image(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(denied) = upload_denied(&state, &headers, uri.query(), true) {
        return denied;
    }
    let thread = params.get("threadId").cloned().unwrap_or_default();
    let denied = crate::client_access::http_access_denied(&state, &params, move |access| {
        access.may_use_thread(&thread)
    });
    if let Some(resp) = denied.await {
        return with_cors(resp, &headers);
    }
    let folder = state.config.terminal_images_dir();
    let saved =
        tokio::task::spawn_blocking(move || crate::terminal_images::save(&folder, &body)).await;
    match saved.map_err(std::io::Error::other).and_then(|saved| saved) {
        Ok(Some(path)) => {
            let resp = (StatusCode::CREATED, Json(json!({ "path": path }))).into_response();
            with_cors(resp, &headers)
        }
        Ok(None) => {
            let message = "Only PNG, JPEG, GIF, WebP and BMP pictures can go into a terminal.";
            error_response(StatusCode::UNSUPPORTED_MEDIA_TYPE, message, &headers)
        }
        Err(error) => {
            let message = format!("The picture could not be saved: {error}");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, &message, &headers)
        }
    }
}

const NOSNIFF: (axum::http::HeaderName, &str) =
    (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff");
/// Files of a project and of other sites stay inert when they are opened by themselves.
const INERT: (axum::http::HeaderName, &str) = (
    axum::http::header::CONTENT_SECURITY_POLICY,
    "sandbox; default-src 'none'; style-src 'unsafe-inline'",
);
const EXPOSE_NAME: (axum::http::HeaderName, &str) = (
    axum::http::header::ACCESS_CONTROL_EXPOSE_HEADERS,
    "Content-Disposition",
);

fn with_cors(mut resp: Response, headers: &HeaderMap) -> Response {
    attach_dev_cors_headers(&mut resp, headers);
    resp
}

pub async fn get_workspace_download(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if auth::should_reject_untrusted_host(&headers, &state.config) {
        return untrusted_host_response(&headers);
    }
    if state.config.requires_auth() {
        let Some(session) = auth::authenticate_request(&state, &headers, uri.query()) else {
            return unauthorized_response(&headers);
        };
        if session.role != "owner" {
            let message = "Owner authorization is required for this operation.";
            return error_response(StatusCode::FORBIDDEN, message, &headers);
        }
    }
    let param = |key: &str| {
        params
            .get(key)
            .map(|value| value.trim())
            .unwrap_or_default()
    };
    let (cwd, relative) = (param("cwd"), param("path"));
    if !Path::new(cwd).is_absolute() || relative.is_empty() {
        let message = "Workspace download parameters are invalid.";
        return error_response(StatusCode::BAD_REQUEST, message, &headers);
    }
    let target = match resolve_contained_path(Path::new(cwd), relative) {
        Ok(target) => target,
        Err(message) => return error_response(StatusCode::BAD_REQUEST, message, &headers),
    };
    let wanted = target.to_string_lossy().into_owned();
    let denied = crate::client_access::http_access_denied(&state, &params, move |access| {
        access.may_download_path(&wanted)
    });
    if let Some(resp) = denied.await {
        return with_cors(resp, &headers);
    }
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let shown = relative.to_string();
    let mut name = if name.is_empty() {
        "folder".into()
    } else {
        name.into_owned()
    };
    let folder = target.is_dir();
    let mime = mime_guess::from_path(&target).first_or_octet_stream();
    let body = tokio::task::spawn_blocking(move || {
        use crate::file_response::{file_body, folder_entries, zip_body};
        if target.is_dir() {
            return match folder_entries(&target) {
                Ok(entries) => Ok((zip_body(entries), None)),
                Err(()) => {
                    let message = format!("{shown} is too large to download as one ZIP file.");
                    Err((StatusCode::BAD_REQUEST, message))
                }
            };
        }
        let opened = std::fs::metadata(&target).and_then(|meta| {
            // Opening a pipe would wait for its other end.
            if !meta.is_file() {
                return Err(std::io::ErrorKind::InvalidInput.into());
            }
            Ok((std::fs::File::open(&target)?, meta.len()))
        });
        match opened {
            Ok((file, size)) => Ok((file_body(file, 0, size), Some(size))),
            Err(error) => {
                let status = match error.kind() {
                    std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
                    std::io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
                    std::io::ErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
                    _ => StatusCode::INTERNAL_SERVER_ERROR,
                };
                Err((status, format!("{shown} could not be read.")))
            }
        }
    });
    let failed =
        |error: tokio::task::JoinError| Err((StatusCode::INTERNAL_SERVER_ERROR, error.to_string()));
    let (body, size) = match body.await.unwrap_or_else(failed) {
        Ok(found) => found,
        Err((status, message)) => return error_response(status, &message, &headers),
    };
    if folder {
        name.push_str(".zip");
    }
    let kind = if folder {
        "application/zip"
    } else {
        mime.as_ref()
    };
    let resp = (
        [
            NOSNIFF,
            EXPOSE_NAME,
            (CACHE_CONTROL, "no-store"),
            (CONTENT_TYPE, kind),
        ],
        [(CONTENT_DISPOSITION, content_disposition(&name))],
        body,
    );
    let mut resp = resp.into_response();
    if let Some(size) = size {
        resp.headers_mut().insert(CONTENT_LENGTH, size.into());
    }
    with_cors(resp, &headers)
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

/// Kinds of files the app previews (TypeScript `isSupportedLocalPreviewFilePath`).
#[derive(Clone, Copy, PartialEq)]
enum PreviewKind {
    Image,
    Video,
    Document,
}

fn preview_kind(path: &Path) -> Option<PreviewKind> {
    if crate::client_access::is_supported_local_image_path(path) {
        return Some(PreviewKind::Image);
    }
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "m4v" | "mkv" | "mov" | "mp4" | "ogv" | "webm" | "aac" | "flac" | "m4a" | "mp3" | "oga"
        | "ogg" | "opus" | "wav" => Some(PreviewKind::Video),
        "pdf" | "docx" | "docm" | "dotx" | "doc" | "xlsx" | "xlsm" | "xltx" | "xls" | "pptx"
        | "pptm" | "ppsx" | "potx" | "ppt" | "odt" | "ods" | "odp" | "rtf" => {
            Some(PreviewKind::Document)
        }
        _ => None,
    }
}

/// Whether a file may be shown without a grant: one of the workspace, of a scratch folder, or a
/// picture where agents leave them (TypeScript `resolveAllowedLocalPreviewFile`).
fn may_preview(state: &AppState, file: &Path, kind: PreviewKind, cwd: Option<&str>) -> bool {
    use crate::client_access::{
        antigravity_brain_image_roots, find_git_root, is_path_within, temporary_directory_roots,
        SCRATCH_WORKSPACES_DIRNAME,
    };
    let within =
        |root: &Path| std::fs::canonicalize(root).is_ok_and(|root| is_path_within(&root, file));
    if let Some(cwd) = cwd.and_then(|cwd| std::fs::canonicalize(cwd).ok()) {
        let root = find_git_root(&cwd).unwrap_or(cwd);
        if within(&root) {
            return true;
        }
    }
    let base = &state.config.base_dir;
    let temporary = temporary_directory_roots();
    let mut scratch = temporary.iter().chain([base]);
    if scratch.any(|root| within(&root.join(SCRATCH_WORKSPACES_DIRNAME))) {
        return true;
    }
    if kind == PreviewKind::Document {
        return false;
    }
    let kept = [base, &state.config.attachments_dir];
    if temporary.iter().chain(kept).any(|root| within(root)) {
        return true;
    }
    if kind != PreviewKind::Image {
        return false;
    }
    let homes = crate::provider_accounts::codex_homes(&state.config, &load_settings(state));
    let generated = homes.iter().any(|home| {
        // A link must not turn the folder into a way out of the home.
        let images = std::fs::canonicalize(home.join("generated_images"));
        let home = std::fs::canonicalize(home);
        matches!((images, home), (Ok(images), Ok(home))
            if is_path_within(&home, &images) && is_path_within(&images, file))
    });
    let brain = antigravity_brain_image_roots(&state.config.home_dir);
    generated || brain.iter().any(|root| within(root))
}

pub fn lookup_local_file_preview_grant(state: &AppState, grant_id: &str) -> Option<PathBuf> {
    let mut guard = state.local_file_preview_grants.lock().ok()?;
    let now = std::time::Instant::now();
    guard.retain(|_, (_, expires)| *expires > now);
    guard.get(grant_id).map(|(p, _)| p.clone())
}

fn open_file(path: &Path) -> Option<(std::fs::File, u64)> {
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok().filter(|meta| meta.is_file())?;
    Some((file, meta.len()))
}

pub async fn get_local_image(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if auth::should_reject_untrusted_host(&headers, &state.config) {
        return untrusted_host_response(&headers);
    }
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

    let requested = params
        .get("path")
        .map(|path| path.trim())
        .unwrap_or_default();
    let cwd = params.get("cwd").map(|cwd| cwd.trim());
    let cwd = cwd.filter(|cwd| !cwd.is_empty()).map(str::to_string);
    let requested = normalize_local_preview_path(requested);
    let lookup_state = state.clone();
    let found = tokio::task::spawn_blocking(move || {
        if let Some(granted) = grant_path {
            return Some(granted);
        }
        if requested.is_empty() {
            return None;
        }
        // An absolute path replaces the folder it is joined to.
        let path = cwd
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_default()
            .join(&requested);
        let file = std::fs::canonicalize(path).ok()?;
        let kind = preview_kind(&file)?;
        may_preview(&lookup_state, &file, kind, cwd.as_deref()).then_some(file)
    });
    let not_found = || error_response(StatusCode::NOT_FOUND, "File not found.", &headers);
    let Ok(Some(target)) = found.await else {
        return not_found();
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

    let as_pdf = params.get("as").is_some_and(|value| value == "pdf");
    let target = if as_pdf && crate::office_pdf::can_convert(&target) {
        match crate::office_pdf::pdf_of(&target, &state.config.state_dir).await {
            Ok(pdf) => pdf,
            Err(error) => return error_response(StatusCode::NOT_IMPLEMENTED, &error, &headers),
        }
    } else {
        target
    };

    let Some((file, size)) = open_file(&target) else {
        return not_found();
    };
    let download = params
        .get("download")
        .is_some_and(|value| matches!(value.as_str(), "1" | "true"));
    let range = headers.get(RANGE).and_then(|range| range.to_str().ok());
    let range = crate::file_response::byte_range(range.filter(|_| !download), size);
    let Ok(range) = range else {
        let whole = [(CONTENT_RANGE, format!("bytes */{size}"))];
        return with_cors(
            (StatusCode::RANGE_NOT_SATISFIABLE, whole).into_response(),
            &headers,
        );
    };
    let mime = mime_guess::from_path(&target).first_or_octet_stream();
    let kind = mime.as_ref();
    let (first, length) = match range {
        Some((first, last)) => (first, last - first + 1),
        None => (0, size),
    };
    let resp = (
        [
            NOSNIFF,
            (ACCEPT_RANGES, "bytes"),
            (CACHE_CONTROL, "private, max-age=60"),
        ],
        [(CONTENT_TYPE, kind)],
        crate::file_response::file_body(file, first, length),
    );
    let mut resp = resp.into_response();
    let sent = resp.headers_mut();
    sent.insert(CONTENT_LENGTH, length.into());
    if kind == "image/svg+xml" || kind == "text/html" {
        sent.insert(INERT.0, HeaderValue::from_static(INERT.1));
    }
    if download || kind == "text/html" {
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        if let Ok(value) = HeaderValue::from_str(&content_disposition(&name)) {
            sent.insert(CONTENT_DISPOSITION, value);
        }
    }
    if let Some((first, last)) = range {
        let part = format!("bytes {first}-{last}/{size}");
        if let Ok(part) = HeaderValue::from_str(&part) {
            sent.insert(CONTENT_RANGE, part);
        }
        *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
    }
    with_cors(resp, &headers)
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
        MAX_ATTACHMENT_FILE_BYTES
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
            if let Err(error) = db.reserve_managed_attachment(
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
            ) {
                let error = format!("Failed to record attachment: {error}");
                let mut resp = (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": error })),
                )
                    .into_response();
                attach_dev_cors_headers(&mut resp, &headers);
                return resp;
            }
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
            let saved =
                db.finalize_managed_attachment(&id, upload_len, &sha_hex, &staging_expires_at);
            // A file the message cannot claim would vanish from it later.
            if !matches!(saved, Ok(true)) {
                let _ = std::fs::remove_file(&target);
                let mut resp = (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Failed to record attachment." })),
                )
                    .into_response();
                attach_dev_cors_headers(&mut resp, &headers);
                return resp;
            }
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
            // A page from before an update asks for a file that is gone; the app is no answer.
            _ if is_hashed_asset => {
                return (StatusCode::NOT_FOUND, [(CACHE_CONTROL, "no-store")], "Not found").into_response();
            }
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
    headers: HeaderMap,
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
    let Some((file, size)) = open_file(&target) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Preview file not found." })),
        )
            .into_response();
    };
    // Media in the page is asked for in parts.
    let range = headers.get(RANGE).and_then(|range| range.to_str().ok());
    let Ok(range) = crate::file_response::byte_range(range, size) else {
        let whole = [(CONTENT_RANGE, format!("bytes */{size}"))];
        return (StatusCode::RANGE_NOT_SATISFIABLE, whole).into_response();
    };
    let (first, last) = range.unwrap_or((0, size.saturating_sub(1)));
    let length = if size == 0 { 0 } else { last - first + 1 };
    let mime = mime_guess::from_path(&target).first_or_octet_stream();
    let mut resp = (
        [
            NOSNIFF,
            (ACCEPT_RANGES, "bytes"),
            (CACHE_CONTROL, "private, no-store"),
            (axum::http::header::REFERRER_POLICY, "no-referrer"),
            (
                axum::http::header::CONTENT_SECURITY_POLICY,
                "sandbox allow-scripts allow-forms allow-popups allow-modals allow-downloads",
            ),
        ],
        [(CONTENT_TYPE, mime.as_ref())],
        crate::file_response::file_body(file, first, length),
    )
        .into_response();
    resp.headers_mut().insert(CONTENT_LENGTH, length.into());
    if range.is_some() {
        if let Ok(part) = HeaderValue::from_str(&format!("bytes {first}-{last}/{size}")) {
            resp.headers_mut().insert(CONTENT_RANGE, part);
        }
        *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
    }
    resp
}

const SHARED: (axum::http::HeaderName, &str) = (
    axum::http::HeaderName::from_static("cross-origin-resource-policy"),
    "cross-origin",
);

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
    let project = PathBuf::from(cwd);
    let icon = tokio::task::spawn_blocking(move || {
        let path = crate::project_favicon::find(&project)?;
        let kind = mime_guess::from_path(&path).first_or_octet_stream();
        Some((std::fs::read(path).ok()?, kind))
    });
    // Kept like a found one, so that a list of projects does not search their folders again.
    let cached = (CACHE_CONTROL, "public, max-age=3600");
    let resp = match icon.await {
        Ok(Some((bytes, kind))) => {
            let shown = [
                cached,
                SHARED,
                NOSNIFF,
                INERT,
                (CONTENT_TYPE, kind.as_ref()),
            ];
            (shown, bytes).into_response()
        }
        _ => (StatusCode::NO_CONTENT, [cached, SHARED]).into_response(),
    };
    with_cors(resp, &headers)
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
    let address = match raw_input.contains("://") {
        true => raw_input.to_string(),
        false => format!("https://{raw_input}"),
    };
    let host = reqwest::Url::parse(&address).ok();
    let host = host.and_then(|url| Some(url.domain()?.to_ascii_lowercase()));
    let icon = match &host {
        Some(host) => site_icon(host).await,
        None => None,
    };
    let resp = match icon {
        Some((bytes, kind)) => {
            let shown = [
                (CACHE_CONTROL, "public, max-age=86400"),
                SHARED,
                NOSNIFF,
                INERT,
            ];
            (shown, [(CONTENT_TYPE, kind)], bytes).into_response()
        }
        None => {
            let kept = [(CACHE_CONTROL, "public, max-age=3600"), SHARED];
            (StatusCode::NO_CONTENT, kept).into_response()
        }
    };
    with_cors(resp, &headers)
}

const MAX_SITE_ICON_BYTES: usize = 512 * 1024;

/// The icon of a site: `/favicon.ico`, or else the one its front page names. Only the site itself
/// is asked, never an icon service, so nobody else learns which links a chat shows.
async fn site_icon(host: &str) -> Option<(Vec<u8>, String)> {
    let page = reqwest::Url::parse(&format!("https://{host}/")).ok()?;
    if let Some(icon) = site_image(page.join("/favicon.ico").ok()?).await {
        return Some(icon);
    }
    let (page, kind, html) = site_file(page, true).await?;
    if !kind.starts_with("text/html") {
        return None;
    }
    for icon in named_site_icons(&page, &String::from_utf8_lossy(&html)) {
        if let Some(icon) = site_image(icon).await {
            return Some(icon);
        }
    }
    None
}

/// Only a picture: this server hands it on under its own name, where a page could act as the app.
async fn site_image(url: reqwest::Url) -> Option<(Vec<u8>, String)> {
    let (_, kind, bytes) = site_file(url, false).await?;
    (kind.starts_with("image/") && !bytes.is_empty()).then_some((bytes, kind))
}

/// The icons a page names, best first, at most three.
fn named_site_icons(page: &reqwest::Url, html: &str) -> Vec<reqwest::Url> {
    static TAG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)<link\b[^<>]*>").expect("link tag pattern")
    });
    static ATTRIBUTE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)\s(rel|href)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))"#)
            .expect("link attribute pattern")
    });
    let mut icons = Vec::new();
    for tag in TAG.find_iter(html) {
        let (mut rel, mut href) = (String::new(), String::new());
        for found in ATTRIBUTE.captures_iter(tag.as_str()) {
            let value = (2..5).find_map(|group| found.get(group));
            let value = value.map(|value| value.as_str()).unwrap_or_default();
            match found[1].to_ascii_lowercase().as_str() {
                "rel" => rel = value.to_ascii_lowercase(),
                _ => href = value.trim().replace("&amp;", "&"),
            }
        }
        let names = |name: &str| rel.split_ascii_whitespace().any(|word| word == name);
        let rank = match () {
            () if names("icon") => 0,
            () if names("apple-touch-icon") => 1,
            () => continue,
        };
        let url = page.join(&href).ok().filter(|url| url.scheme() == "https");
        if let Some(url) = url.filter(|_| !href.is_empty()) {
            icons.push((rank, url));
        }
    }
    icons.sort_by_key(|(rank, _)| *rank);
    icons.truncate(3);
    icons.into_iter().map(|(_, url)| url).collect()
}

/// A file from a public address, with the address it was found at and its lower-case kind. A page
/// is cut at the limit, because its head comes first; any other file over the limit is refused.
async fn site_file(mut url: reqwest::Url, page: bool) -> Option<(reqwest::Url, String, Vec<u8>)> {
    for _ in 0..4 {
        let client = crate::rpc::server_and_provider::mcp::pinned_client(&url)
            .await
            .ok()?;
        let asked = client
            .get(url.clone())
            .header(
                axum::http::header::USER_AGENT,
                "Mozilla/5.0 (compatible; favicon)",
            )
            .timeout(std::time::Duration::from_secs(3));
        let mut answer = asked.send().await.ok()?;
        if answer.status().is_redirection() {
            let next = answer.headers().get(axum::http::header::LOCATION)?;
            url = url.join(next.to_str().ok()?).ok()?;
            // Many sites keep it on another host; its address is checked like the first one.
            if url.scheme() != "https" {
                return None;
            }
            continue;
        }
        if !answer.status().is_success() {
            return None;
        }
        let kind = answer.headers().get(CONTENT_TYPE)?.to_str().ok()?;
        let kind = kind.to_ascii_lowercase();
        let mut bytes = Vec::new();
        while let Some(chunk) = answer.chunk().await.ok()? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > MAX_SITE_ICON_BYTES {
                if page {
                    break;
                }
                return None;
            }
        }
        return Some((url, kind, bytes));
    }
    None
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
    // The web shows these answers as they are.
    let refuse = |status: StatusCode, message: &str| {
        with_cors((status, message.to_string()).into_response(), &headers)
    };
    let running = "Thread is still running. Wait for the current turn to finish before exporting.";
    if state.turn_runtime.has_active_turn(thread_id).await {
        return refuse(StatusCode::CONFLICT, running);
    }
    let thread = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.get_thread_json(thread_id).ok().flatten());
    let Some(thread) = thread else {
        return refuse(StatusCode::NOT_FOUND, "Not Found");
    };
    if thread["latestTurn"]["state"] == "running" {
        return refuse(StatusCode::CONFLICT, running);
    }
    let messages = thread["messages"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if messages.iter().any(|message| message["streaming"] == true) {
        let message = "Thread has a streaming message. Wait for the current response to finish before exporting.";
        return refuse(StatusCode::CONFLICT, message);
    }
    let mut entries = thread_archive(&thread, messages);
    let attachments = messages
        .iter()
        .flat_map(|message| message["attachments"].as_array().into_iter().flatten());
    let attachment_ids: Vec<(&str, &str)> = attachments
        .filter_map(|file| {
            let id = file["id"].as_str()?;
            Some((id, file["name"].as_str().unwrap_or(id)))
        })
        .collect();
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
        if let Some(path) = found {
            let name = att_name.replace(['/', '\\', '\0'], "_");
            let name = format!("attachments/{att_id}-{name}");
            entries.push((name, Content::File(path)));
        }
    }
    let name = thread_archive_name(&thread);
    let resp = (
        [
            EXPOSE_NAME,
            (CONTENT_TYPE, "application/zip"),
            (CACHE_CONTROL, "no-store"),
        ],
        [(CONTENT_DISPOSITION, content_disposition(&name))],
        crate::file_response::zip_body(entries),
    );
    with_cors(resp.into_response(), &headers)
}

/// `thread.json` and `transcript.md` (TypeScript `exportThreadArchive.ts`).
fn thread_archive(thread: &Value, messages: &[Value]) -> Vec<(String, Content)> {
    let picked = |from: &Value, keys: &[&str]| {
        let mut kept = serde_json::Map::new();
        for key in keys {
            let value = &from[*key];
            if !value.is_null() && !value.as_array().is_some_and(Vec::is_empty) {
                kept.insert(key.to_string(), value.clone());
            }
        }
        kept
    };
    let mut document = serde_json::Map::from_iter([("threadId".into(), thread["id"].clone())]);
    document.extend(picked(
        thread,
        &[
            "title",
            "modelSelection",
            "runtimeMode",
            "createdAt",
            "updatedAt",
        ],
    ));
    const MESSAGE: &[&str] = &[
        "id",
        "role",
        "text",
        "source",
        "attachments",
        "skills",
        "mentions",
        "createdAt",
        "updatedAt",
    ];
    let shown = messages
        .iter()
        .map(|message| Value::Object(picked(message, MESSAGE)));
    document.insert("messages".into(), shown.collect());

    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let mut transcript = format!("# {}\n\n> Exported from Saint.\n", text(&thread["title"]));
    for message in messages {
        let heading = match message["role"].as_str() {
            Some("user") => "User",
            Some("assistant") => "Assistant",
            Some("system") => "System",
            _ => "Message",
        };
        transcript.push_str(&format!(
            "\n## {heading} `{}`\n\n{}\n",
            text(&message["createdAt"]),
            text(&message["text"])
        ));
    }
    let document = format!("{:#}", Value::Object(document));
    vec![
        ("thread.json".into(), Content::Bytes(document.into_bytes())),
        (
            "transcript.md".into(),
            Content::Bytes(transcript.into_bytes()),
        ),
    ]
}

fn thread_archive_name(thread: &Value) -> String {
    let title = thread["title"].as_str().unwrap_or_default().to_lowercase();
    let mut slug = String::new();
    for ch in title.trim().chars() {
        match ch {
            'a'..='z' | '0'..='9' => slug.push(ch),
            _ if slug.is_empty() || slug.ends_with('-') => {}
            _ => slug.push('-'),
        }
    }
    let slug = slug.trim_end_matches('-');
    let slug = if slug.is_empty() {
        "thread"
    } else {
        &slug[..slug.len().min(48)]
    };
    let day = thread["updatedAt"].as_str().unwrap_or_default();
    let day = day.get(..10).unwrap_or_default().replace('-', "");
    format!("saint-thread-{slug}-{day}.zip")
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
    let param = |key: &str| {
        params
            .get(key)
            .map(|value| value.trim())
            .unwrap_or_default()
    };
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
            } else if error.message.ends_with("' is unavailable.") {
                // The chosen account is off or gone.
                StatusCode::CONFLICT
            } else if error.code.as_deref() == Some("INVALID_INPUT")
                || !matches!(param("provider"), "" | "codex")
            {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            error_response(status, &error.message, &headers)
        }
    }
}

#[cfg(test)]
mod file_route_tests {
    use super::*;

    #[test]
    fn an_export_has_only_the_conversation() {
        let message = json!({
            "id": "m1", "role": "user", "text": "Hi", "source": "native", "turnId": "u1",
            "attachments": [], "createdAt": "2026-12-23T01:02:03.000Z", "updatedAt": "u",
        });
        let thread = json!({
            "id": "t1", "title": "Đổi tên: my App!", "updatedAt": "2026-12-23T01:02:03.000Z",
            "worktreePath": "/home/me/secret",
        });
        let name = thread_archive_name(&thread);
        assert_eq!(name, "saint-thread-i-t-n-my-app-20261223.zip");
        let entries = thread_archive(&thread, &[message]);
        let text = |index: usize| match &entries[index].1 {
            Content::Bytes(bytes) => String::from_utf8(bytes.clone()).unwrap(),
            Content::File(_) => unreachable!(),
        };
        let document: Value = serde_json::from_str(&text(0)).unwrap();
        assert_eq!(document["threadId"], "t1");
        assert!(document.get("worktreePath").is_none());
        let kept = document["messages"][0].as_object().unwrap();
        assert_eq!(kept.len(), 6);
        assert_eq!(
            text(1),
            "# Đổi tên: my App!\n\n> Exported from Saint.\n\n## User `2026-12-23T01:02:03.000Z`\n\nHi\n"
        );
    }

    #[test]
    fn pictures_outside_the_project_are_shown_from_known_places_only() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let mut state = AppState::with_db(None, None);
        let config = Arc::make_mut(&mut state.config);
        config.base_dir = root.join("saint");
        config.attachments_dir = root.join("saint/attachments");
        config.home_dir = root.join("home");
        let settings = json!({ "providers": { "codex": { "homePath": root.join("codex") } } });
        config.settings_path = root.join("settings.json");
        std::fs::write(&config.settings_path, settings.to_string()).unwrap();
        let shown = |path: &str| {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "x").unwrap();
            let cwd = root.join("project/web");
            std::fs::create_dir_all(root.join("project/.git")).unwrap();
            std::fs::create_dir_all(&cwd).unwrap();
            let kind = preview_kind(&file);
            kind.is_some_and(|kind| may_preview(&state, &file, kind, cwd.to_str()))
        };
        assert!(shown("project/docs/plan.pdf"));
        assert!(shown("project/docs/plan.docx"));
        assert!(!shown("saint/report.xlsx"));
        assert!(shown("codex/generated_images/t/a.png"));
        assert!(shown("saint/shots/a.png"));
        assert!(!shown("codex/a.png"));
        assert!(!shown("saint/report.pdf"));
        assert!(!shown("saint/userdata/settings.json"));
        assert!(!shown("elsewhere/a.png"));
    }

    #[tokio::test]
    async fn a_site_icon_is_never_asked_of_this_network() {
        for host in ["localhost", "saint.localhost", "router", "a.b."] {
            assert!(site_icon(host).await.is_none(), "{host}");
        }
    }

    #[test]
    fn a_page_names_its_icons() {
        let page = reqwest::Url::parse("https://example.org/docs/").unwrap();
        let named = |html: &str| -> Vec<String> {
            let icons = named_site_icons(&page, html);
            icons.into_iter().map(String::from).collect()
        };
        assert_eq!(
            named(
                r##"<link rel="mask-icon" href="/mask.svg"><link rel="fluid-icon" href="/fluid.png">
                <link rel="apple-touch-icon" href="/touch.png">
                <link class="x" rel="alternate icon" data-href="/no.png" href="https://cdn.example.net/a.png?v=1&amp;w=2">
                <link href='logo.svg' rel='shortcut icon'>"##
            ),
            [
                "https://cdn.example.net/a.png?v=1&w=2",
                "https://example.org/docs/logo.svg",
                "https://example.org/touch.png",
            ]
        );
        assert!(named("<link rel=icon href=data:,>").is_empty());
        assert!(named(r#"<link rel="icon" href="http://example.org/a.png">"#).is_empty());
        assert!(named(r#"<link rel="stylesheet" href="/icon.css">"#).is_empty());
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
    async fn a_terminal_picture_needs_this_app_and_gets_a_path() {
        let home = std::env::temp_dir().join(format!("saint-ti-{}", uuid::Uuid::new_v4()));
        let mut state = AppState::with_db(None, None);
        Arc::make_mut(&mut state.config).state_dir = home.clone();
        let state = Arc::new(state);
        let send = |origin: &'static str, body: &'static [u8]| {
            let mut headers = HeaderMap::new();
            headers.insert(ORIGIN, HeaderValue::from_static(origin));
            let query = Query(HashMap::from([("threadId".to_string(), "t".to_string())]));
            let uri = axum::http::Uri::from_static("/api/terminal/image");
            let body = axum::body::Bytes::from_static(body);
            post_terminal_image(State(state.clone()), headers, uri, query, body)
        };
        let png = b"\x89PNG\r\n\x1a\nx";
        let app = "http://localhost:3773";
        let refused = send("https://evil.example", png).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let script = send(app, b"rm -rf /").await;
        assert_eq!(script.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert!(!home.exists());
        let saved = send(app, png).await;
        assert_eq!(saved.status(), StatusCode::CREATED);
        let body = axum::body::to_bytes(saved.into_body(), 4096).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        let path = Path::new(body["path"].as_str().unwrap());
        assert!(path.is_absolute() && path.starts_with(&home));
        assert_eq!(std::fs::read(path).unwrap(), png);
        std::fs::remove_dir_all(home).unwrap();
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
        assert_eq!(
            upload(&state, &dir, "a.txt", app).await,
            StatusCode::CREATED
        );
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

    #[tokio::test]
    async fn a_missing_asset_is_not_answered_with_the_app() {
        let base = std::env::temp_dir().join(format!("saint-static-{}", Uuid::new_v4()));
        std::fs::create_dir_all(base.join("assets")).unwrap();
        std::fs::write(base.join("index.html"), "<html>").unwrap();
        std::fs::write(base.join("assets/new.js"), "1").unwrap();
        let mut state = AppState::with_db(None, None);
        Arc::make_mut(&mut state.config).static_dir = base.clone();
        for (path, status, cached) in [
            ("/assets/new.js", 200, "public, max-age=31536000, immutable"),
            ("/assets/old.js", 404, "no-store"),
            ("/some/route", 200, "no-cache"),
        ] {
            let answer = serve_static_or_spa(&state, path, &HeaderMap::new()).await;
            assert_eq!((answer.status().as_u16(), &answer.headers()[CACHE_CONTROL]), (status, &HeaderValue::from_static(cached)), "{path}");
        }
        let _ = std::fs::remove_dir_all(base);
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
                .finalize_managed_attachment(
                    MANAGED_B,
                    1,
                    &"0".repeat(64),
                    "2099-01-01T00:00:00.000Z"
                )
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
        assert_eq!(
            managed_own,
            (StatusCode::OK, Value::String("m".to_string()))
        );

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
