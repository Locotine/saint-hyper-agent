//! Native Authentication, Session Cookie, Pairing Token, WS Token, and Origin
//! CSRF policy — replaces `apps/server/src/auth/*` and `trustedOrigins.ts`.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header::SET_COOKIE},
    response::{IntoResponse, Response},
};
use chrono::{Duration, Utc};
use rand::{Rng, distributions::Alphanumeric};
use saint_sqlite::repo::{AuthPairingLinkRow, AuthSessionRow};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    config::{ServerConfig, is_loopback_host, is_wildcard_host},
};

pub const SESSION_COOKIE_NAME: &str = "saint_session";
const PAIRING_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

#[derive(Debug, Clone)]
pub struct WsTicket {
    pub session_id: String,
    pub expires_at: chrono::DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct AuthenticatedSession {
    pub session_id: String,
    pub role: String,
    pub subject: String,
    pub method: String,
    pub credential_source: String,
}

#[derive(Default)]
pub struct AuthRuntime {
    ws_tickets: Mutex<HashMap<String, WsTicket>>,
}

impl AuthRuntime {
    pub fn issue_ws_ticket(&self, session_id: &str) -> (String, String) {
        let token: String = rand::thread_rng()
            .sample_iter(&Alphanumeric)
            .take(40)
            .map(char::from)
            .collect();
        let expires_at = Utc::now() + Duration::minutes(2);
        self.ws_tickets.lock().unwrap().insert(
            token.clone(),
            WsTicket {
                session_id: session_id.to_string(),
                expires_at,
            },
        );
        (token, expires_at.to_rfc3339())
    }

    pub fn consume_or_verify_ws_ticket(&self, token: &str) -> Option<String> {
        let mut guard = self.ws_tickets.lock().unwrap();
        let now = Utc::now();
        guard.retain(|_, v| v.expires_at > now);
        guard.remove(token).map(|t| t.session_id)
    }

    pub fn revoke_tickets_for_session(&self, session_id: &str) {
        self.ws_tickets
            .lock()
            .unwrap()
            .retain(|_, v| v.session_id != session_id);
    }
}

pub fn generate_pairing_credential() -> String {
    let mut rng = rand::thread_rng();
    (0..12)
        .map(|_| PAIRING_ALPHABET[rng.gen_range(0..PAIRING_ALPHABET.len())] as char)
        .collect()
}

pub fn generate_session_id() -> String {
    format!(
        "{}-{}",
        Uuid::new_v4(),
        rand::thread_rng()
            .sample_iter(&Alphanumeric)
            .take(24)
            .map(char::from)
            .collect::<String>()
    )
}

pub fn parse_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get("cookie")?.to_str().ok()?;
    for part in raw.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == name {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

pub fn parse_bearer(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("authorization")?.to_str().ok()?;
    let rest = raw.strip_prefix("Bearer ")?;
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn auth_descriptor(config: &ServerConfig) -> Value {
    let remote_reachable =
        is_wildcard_host(&config.host) || !config.is_loopback() || config.public_url.is_some();
    let policy = if config.mode == "desktop" {
        if remote_reachable {
            "remote-reachable"
        } else {
            "desktop-managed-local"
        }
    } else if remote_reachable {
        "remote-reachable"
    } else {
        "loopback-browser"
    };
    let methods: Vec<&str> = if policy == "desktop-managed-local" {
        vec!["desktop-bootstrap"]
    } else if (config.mode == "desktop" && remote_reachable)
        || (config.auth_token.is_some() && !remote_reachable)
    {
        vec!["desktop-bootstrap", "one-time-token"]
    } else {
        vec!["one-time-token"]
    };
    json!({
        "policy": policy,
        "required": config.requires_auth(),
        "bootstrapMethods": methods,
        "sessionMethods": ["browser-session-cookie", "bearer-session-token"],
        "sessionCookieName": SESSION_COOKIE_NAME,
        "cookieName": SESSION_COOKIE_NAME,
    })
}

pub fn is_trusted_origin(origin: &str, headers: &HeaderMap, config: &ServerConfig) -> bool {
    let trimmed = origin.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "null" {
        return false;
    }
    if matches!(
        trimmed,
        "http://tauri.localhost"
            | "https://tauri.localhost"
            | "tauri://localhost"
            | "saint://app"
            | "saint-beta://app"
            | "saint-canary://app"
            | "saint-cua://app"
    ) {
        return true;
    }
    if let Some(pub_url) = &config.public_url {
        if let Ok(parsed) = reqwest::Url::parse(pub_url) {
            if parsed.origin().ascii_serialization() == trimmed {
                return true;
            }
        }
    }
    if let Ok(dev_url) = std::env::var("VITE_DEV_SERVER_URL") {
        if let Ok(parsed) = reqwest::Url::parse(dev_url.trim()) {
            if parsed.origin().ascii_serialization() == trimmed {
                return true;
            }
        }
    }
    if config.is_loopback() && config.public_url.is_none() {
        if let Ok(parsed) = reqwest::Url::parse(trimmed) {
            if matches!(parsed.scheme(), "http" | "https")
                && parsed.host_str().is_some_and(is_loopback_host)
            {
                return true;
            }
        }
    }
    let host_hdr = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    let request_origin_http = format!("http://{host_hdr}");
    let request_origin_https = format!("https://{host_hdr}");
    if trimmed == request_origin_http || trimmed == request_origin_https {
        let host_only = host_hdr.split(':').next().unwrap_or(host_hdr);
        if is_loopback_host(host_only) || is_wildcard_host(&config.host) || host_only.eq_ignore_ascii_case(&config.host) {
            return true;
        }
    }
    false
}

pub fn should_reject_untrusted_origin(headers: &HeaderMap, config: &ServerConfig) -> bool {
    let Some(raw) = headers.get("origin").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    !is_trusted_origin(raw, headers, config)
}

pub fn should_reject_mutation_origin(
    headers: &HeaderMap,
    config: &ServerConfig,
    credential_source: &str,
) -> bool {
    if headers.get("origin").is_none() {
        return credential_source != "bearer";
    }
    should_reject_untrusted_origin(headers, config)
}

fn allows_desktop_bootstrap(config: &ServerConfig) -> bool {
    config.mode == "desktop" || (config.is_loopback() && config.public_url.is_none())
}

fn cookie_secure_flag(config: &ServerConfig) -> &'static str {
    if config
        .public_url
        .as_deref()
        .is_some_and(|u| u.trim().to_ascii_lowercase().starts_with("https://"))
    {
        "; Secure"
    } else {
        ""
    }
}

pub fn percent_decode_query_component(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex_pair = &input[i + 1..i + 3];
                if let Ok(byte) = u8::from_str_radix(hex_pair, 16) {
                    out.push(byte);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn authenticate_headers(state: &AppState, headers: &HeaderMap) -> Option<AuthenticatedSession> {
    let now = Utc::now().to_rfc3339();
    let (token, source) = if let Some(b) = parse_bearer(headers) {
        if allows_desktop_bootstrap(&state.config) {
            if let Some(expected) = &state.config.auth_token {
                if b == *expected {
                    return Some(AuthenticatedSession {
                        session_id: "desktop-bootstrap".to_string(),
                        role: "owner".to_string(),
                        subject: "desktop-bootstrap".to_string(),
                        method: "bearer-session-token".to_string(),
                        credential_source: "bearer".to_string(),
                    });
                }
            }
        }
        (b, "bearer")
    } else {
        let c = parse_cookie(headers, SESSION_COOKIE_NAME)?;
        (c, "cookie")
    };

    let db = state.db.as_ref()?.lock().ok()?;
    let row = db.get_active_auth_session(&token, &now).ok()??;
    Some(AuthenticatedSession {
        session_id: row.session_id,
        role: row.role,
        subject: row.subject,
        method: row.method,
        credential_source: source.to_string(),
    })
}

pub fn authenticate_ws_upgrade(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<Option<AuthenticatedSession>, (StatusCode, &'static str)> {
    if should_reject_untrusted_origin(headers, &state.config) {
        return Err((StatusCode::FORBIDDEN, "Trusted request origin required."));
    }
    if !state.config.requires_auth() {
        return Ok(None);
    }
    if let Some(sess) = authenticate_headers(state, headers) {
        return Ok(Some(sess));
    }
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some((raw_k, raw_v)) = pair.split_once('=') {
                let k = percent_decode_query_component(raw_k);
                let v = percent_decode_query_component(raw_v);
                if k == "wsToken" {
                    if let Some(session_id) = state.auth.consume_or_verify_ws_ticket(&v) {
                        let now = Utc::now().to_rfc3339();
                        if let Some(db) = state.db.as_ref().and_then(|m| m.lock().ok()) {
                            if let Ok(Some(row)) = db.get_active_auth_session(&session_id, &now) {
                                return Ok(Some(AuthenticatedSession {
                                    session_id: row.session_id,
                                    role: row.role,
                                    subject: row.subject,
                                    method: row.method,
                                    credential_source: "ws-token".to_string(),
                                }));
                            }
                        }
                    }
                } else if k == "token" && allows_desktop_bootstrap(&state.config) {
                    if let Some(expected) = &state.config.auth_token {
                        if v == *expected {
                            return Ok(Some(AuthenticatedSession {
                                session_id: "legacy-loopback".to_string(),
                                role: "owner".to_string(),
                                subject: "legacy-token".to_string(),
                                method: "legacy-token".to_string(),
                                credential_source: "query".to_string(),
                            }));
                        }
                    }
                }
            }
        }
    }
    Err((StatusCode::UNAUTHORIZED, "Authentication required."))
}

pub fn issue_startup_pairing_url(state: &AppState) -> Option<String> {
    if state.config.public_url.is_none() && state.config.is_loopback() {
        return None;
    }
    let credential = generate_pairing_credential();
    let now = Utc::now();
    let expires = now + Duration::hours(24);
    let row = AuthPairingLinkRow {
        id: Uuid::new_v4().to_string(),
        credential: credential.clone(),
        method: "one-time-token".to_string(),
        role: "owner".to_string(),
        subject: "owner-bootstrap".to_string(),
        label: Some("Startup owner pairing".to_string()),
        created_at: now.to_rfc3339(),
        expires_at: expires.to_rfc3339(),
        consumed_at: None,
        revoked_at: None,
    };
    if let Some(db) = state.db.as_ref().and_then(|m| m.lock().ok()) {
        let _ = db.insert_pairing_link(&row);
    }
    let base = state.config.public_url.clone().unwrap_or_else(|| {
        if is_wildcard_host(&state.config.host) {
            format!("http://localhost:{}", state.config.port)
        } else {
            format!("http://{}:{}", state.config.host, state.config.port)
        }
    });
    Some(format!("{}/pair#token={credential}", base.trim_end_matches('/')))
}

// ---------------------------------------------------------------------------
// HTTP Handlers (`/api/auth/*`)
// ---------------------------------------------------------------------------

pub async fn get_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let descriptor = auth_descriptor(&state.config);
    let mut resp = if let Some(sess) = authenticate_headers(&state, &headers) {
        Json(json!({
            "authenticated": true,
            "auth": descriptor,
            "role": sess.role,
            "sessionMethod": sess.method,
        }))
        .into_response()
    } else {
        Json(json!({
            "authenticated": false,
            "auth": descriptor,
        }))
        .into_response()
    };
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

#[derive(Deserialize)]
pub struct BootstrapInput {
    pub credential: String,
}

fn consume_bootstrap_grant(
    state: &AppState,
    credential: &str,
    now_str: &str,
) -> Result<(String, String, Option<String>), (StatusCode, &'static str)> {
    if allows_desktop_bootstrap(&state.config) {
        if let Some(expected) = &state.config.auth_token {
            if credential == expected {
                return Ok((
                    "owner".to_string(),
                    "desktop-bootstrap".to_string(),
                    Some("Desktop app".to_string()),
                ));
            }
        }
    }
    let Some(db_mutex) = &state.db else {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, "Database unavailable."));
    };
    let db = db_mutex.lock().unwrap();
    match db.consume_pairing_link(credential, now_str) {
        Ok(Some(link)) => Ok((link.role, link.subject, link.label)),
        Ok(None) => Err((StatusCode::UNAUTHORIZED, "Invalid bootstrap credential.")),
        Err(_) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to validate bootstrap credential.",
        )),
    }
}

pub async fn post_bootstrap(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(input): Json<BootstrapInput>,
) -> Response {
    let mut resp = post_bootstrap_inner(&state, &input.credential, false);
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn post_bootstrap_bearer(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(input): Json<BootstrapInput>,
) -> Response {
    let mut resp = post_bootstrap_inner(&state, &input.credential, true);
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

fn post_bootstrap_inner(state: &AppState, credential: &str, bearer: bool) -> Response {
    let Some(db_mutex) = &state.db else {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Database unavailable." }))).into_response();
    };
    let now = Utc::now();
    let now_str = now.to_rfc3339();
    let expires = now + Duration::days(30);
    let expires_str = expires.to_rfc3339();

    let (role, subject, label) = match consume_bootstrap_grant(state, credential, &now_str) {
        Ok(grant) => grant,
        Err((status, msg)) => return (status, Json(json!({ "error": msg }))).into_response(),
    };

    let session_method = if bearer {
        "bearer-session-token"
    } else {
        "browser-session-cookie"
    };
    let session_id = generate_session_id();
    let session_row = AuthSessionRow {
        session_id: session_id.clone(),
        subject,
        role: role.clone(),
        method: session_method.to_string(),
        client_label: label,
        client_ip_address: None,
        client_user_agent: None,
        client_device_type: "browser".to_string(),
        client_os: None,
        client_browser: None,
        issued_at: now_str,
        expires_at: expires_str.clone(),
        last_connected_at: None,
        revoked_at: None,
    };
    if db_mutex.lock().unwrap().insert_auth_session(&session_row).is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to create session." })),
        )
            .into_response();
    }

    if bearer {
        return Json(json!({
            "authenticated": true,
            "role": role,
            "sessionMethod": session_method,
            "expiresAt": expires_str,
            "sessionToken": session_id,
        }))
        .into_response();
    }

    let secure_flag = cookie_secure_flag(&state.config);
    let cookie = format!(
        "{SESSION_COOKIE_NAME}={session_id}; HttpOnly; Path=/; SameSite=Lax{secure_flag}"
    );
    let mut resp = Json(json!({
        "authenticated": true,
        "role": role,
        "sessionMethod": session_method,
        "expiresAt": expires_str,
    }))
    .into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(SET_COOKIE, hv);
    }
    resp
}

#[derive(Deserialize, Default)]
pub struct PairingTokenInput {
    pub label: Option<String>,
    pub role: Option<String>,
}

fn error_with_cors(status: StatusCode, msg: &str, headers: &HeaderMap) -> Response {
    let mut resp = (status, Json(json!({ "error": msg }))).into_response();
    crate::http_native::attach_dev_cors_headers(&mut resp, headers);
    resp
}

pub async fn post_pairing_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Some(sess) = authenticate_headers(&state, &headers) else {
        return error_with_cors(StatusCode::UNAUTHORIZED, "Authentication required.", &headers);
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return error_with_cors(StatusCode::FORBIDDEN, "Trusted request origin required.", &headers);
    }
    if sess.role != "owner" {
        return error_with_cors(
            StatusCode::FORBIDDEN,
            "Only owner sessions can create pairing credentials.",
            &headers,
        );
    }
    let input: PairingTokenInput = serde_json::from_slice(&body).unwrap_or_default();
    let credential = generate_pairing_credential();
    let id = Uuid::new_v4().to_string();
    let now = Utc::now();
    let expires = now + Duration::minutes(5);
    let role = input.role.unwrap_or_else(|| "client".to_string());
    let clean_label = input.label.filter(|s| !s.trim().is_empty());
    let row = AuthPairingLinkRow {
        id: id.clone(),
        credential: credential.clone(),
        method: "one-time-token".to_string(),
        role,
        subject: "one-time-token".to_string(),
        label: clean_label.clone(),
        created_at: now.to_rfc3339(),
        expires_at: expires.to_rfc3339(),
        consumed_at: None,
        revoked_at: None,
    };
    if let Some(db) = &state.db {
        if db.lock().unwrap().insert_pairing_link(&row).is_err() {
            return error_with_cors(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to issue pairing credential.",
                &headers,
            );
        }
    }
    let mut payload = json!({
        "id": id,
        "credential": credential,
        "expiresAt": expires.to_rfc3339(),
    });
    if let Some(label) = clean_label {
        payload["label"] = Value::String(label);
    }
    let mut resp = Json(payload).into_response();
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn post_ws_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = authenticate_headers(&state, &headers) else {
        return error_with_cors(StatusCode::UNAUTHORIZED, "Authentication required.", &headers);
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return error_with_cors(StatusCode::FORBIDDEN, "Trusted request origin required.", &headers);
    }
    let (token, expires_at) = state.auth.issue_ws_ticket(&sess.session_id);
    let mut resp = Json(json!({
        "token": token,
        "expiresAt": expires_at,
    }))
    .into_response();
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn post_logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = authenticate_headers(&state, &headers) else {
        return error_with_cors(StatusCode::UNAUTHORIZED, "Authentication required.", &headers);
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return error_with_cors(StatusCode::FORBIDDEN, "Trusted request origin required.", &headers);
    }
    if let Some(db) = &state.db {
        let _ = db.lock().unwrap().revoke_auth_session(&sess.session_id);
    }
    state.auth.revoke_tickets_for_session(&sess.session_id);
    let secure_flag = cookie_secure_flag(&state.config);
    let expired = format!(
        "{SESSION_COOKIE_NAME}=; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; HttpOnly; Path=/; SameSite=Lax{secure_flag}"
    );
    let mut resp = Json(json!({ "ok": true, "revoked": true })).into_response();
    if let Ok(hv) = HeaderValue::from_str(&expired) {
        resp.headers_mut().insert(SET_COOKIE, hv);
    }
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn get_pairing_links(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if state.config.requires_auth() {
        let Some(sess) = authenticate_headers(&state, &headers) else {
            return error_with_cors(StatusCode::UNAUTHORIZED, "Authentication required.", &headers);
        };
        if sess.role != "owner" {
            return error_with_cors(
                StatusCode::FORBIDDEN,
                "Only owner sessions can view pairing credentials.",
                &headers,
            );
        }
    }
    let now = Utc::now().to_rfc3339();
    let rows = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.list_active_pairing_links(&now).ok())
        .unwrap_or_default();
    let links: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let mut obj = json!({
                "id": row.id,
                "credential": row.credential,
                "role": row.role,
                "subject": row.subject,
                "createdAt": row.created_at,
                "expiresAt": row.expires_at,
            });
            if let Some(label) = row.label.filter(|s| !s.trim().is_empty()) {
                obj["label"] = Value::String(label);
            }
            obj
        })
        .collect();
    let mut resp = Json(Value::Array(links)).into_response();
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

#[derive(Deserialize)]
pub struct RevokePairingLinkInput {
    pub id: String,
}

pub async fn post_revoke_pairing_link(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(input): Json<RevokePairingLinkInput>,
) -> Response {
    let Some(sess) = authenticate_headers(&state, &headers) else {
        return error_with_cors(StatusCode::UNAUTHORIZED, "Authentication required.", &headers);
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return error_with_cors(StatusCode::FORBIDDEN, "Trusted request origin required.", &headers);
    }
    if sess.role != "owner" {
        return error_with_cors(
            StatusCode::FORBIDDEN,
            "Only owner sessions can revoke pairing credentials.",
            &headers,
        );
    }
    let revoked = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.revoke_pairing_link(&input.id).ok())
        .unwrap_or(false);
    let mut resp = Json(json!({ "revoked": revoked })).into_response();
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn get_clients(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let current_session = authenticate_headers(&state, &headers);
    if state.config.requires_auth() {
        let Some(ref sess) = current_session else {
            return error_with_cors(StatusCode::UNAUTHORIZED, "Authentication required.", &headers);
        };
        if sess.role != "owner" {
            return error_with_cors(
                StatusCode::FORBIDDEN,
                "Only owner sessions can view connected clients.",
                &headers,
            );
        }
    }
    let current_id = current_session.as_ref().map(|s| s.session_id.as_str());
    let now = Utc::now().to_rfc3339();
    let rows = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.list_active_auth_sessions(&now).ok())
        .unwrap_or_default();
    let clients: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let mut meta = json!({
                "deviceType": match row.client_device_type.as_str() {
                    "desktop" | "mobile" | "tablet" | "bot" => row.client_device_type.as_str(),
                    _ => "unknown",
                }
            });
            if let Some(label) = row.client_label.filter(|s| !s.trim().is_empty()) {
                meta["label"] = Value::String(label);
            }
            if let Some(ip) = row.client_ip_address.filter(|s| !s.trim().is_empty()) {
                meta["ipAddress"] = Value::String(ip);
            }
            if let Some(ua) = row.client_user_agent.filter(|s| !s.trim().is_empty()) {
                meta["userAgent"] = Value::String(ua);
            }
            if let Some(os) = row.client_os.filter(|s| !s.trim().is_empty()) {
                meta["os"] = Value::String(os);
            }
            if let Some(browser) = row.client_browser.filter(|s| !s.trim().is_empty()) {
                meta["browser"] = Value::String(browser);
            }
            json!({
                "sessionId": row.session_id,
                "subject": row.subject,
                "role": row.role,
                "method": row.method,
                "client": meta,
                "issuedAt": row.issued_at,
                "expiresAt": row.expires_at,
                "lastConnectedAt": row.last_connected_at,
                "connected": current_id == Some(row.session_id.as_str()),
                "current": current_id == Some(row.session_id.as_str()),
            })
        })
        .collect();
    let mut resp = Json(Value::Array(clients)).into_response();
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevokeClientInput {
    pub session_id: String,
}

pub async fn post_revoke_client(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(input): Json<RevokeClientInput>,
) -> Response {
    let Some(sess) = authenticate_headers(&state, &headers) else {
        return error_with_cors(StatusCode::UNAUTHORIZED, "Authentication required.", &headers);
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return error_with_cors(StatusCode::FORBIDDEN, "Trusted request origin required.", &headers);
    }
    if sess.role != "owner" {
        return error_with_cors(
            StatusCode::FORBIDDEN,
            "Only owner sessions can revoke client sessions.",
            &headers,
        );
    }
    let revoked = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.revoke_auth_session(&input.session_id).ok())
        .unwrap_or(false);
    state.auth.revoke_tickets_for_session(&input.session_id);
    let mut resp = Json(json!({ "revoked": revoked })).into_response();
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn post_revoke_other_clients(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = authenticate_headers(&state, &headers) else {
        return error_with_cors(StatusCode::UNAUTHORIZED, "Authentication required.", &headers);
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return error_with_cors(StatusCode::FORBIDDEN, "Trusted request origin required.", &headers);
    }
    if sess.role != "owner" {
        return error_with_cors(
            StatusCode::FORBIDDEN,
            "Only owner sessions can revoke other client sessions.",
            &headers,
        );
    }
    let count = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.revoke_other_auth_sessions(&sess.session_id).ok())
        .unwrap_or(0);
    let mut resp = Json(json!({ "revokedCount": count })).into_response();
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}
