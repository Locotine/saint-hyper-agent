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
        guard.get(token).map(|t| t.session_id.clone())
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
    let methods: Vec<&str> = if config.public_url.is_some() || !config.is_loopback() {
        vec!["one-time-token"]
    } else if config.auth_token.is_some() {
        vec!["desktop-bootstrap", "one-time-token"]
    } else {
        vec![]
    };
    json!({
        "required": config.requires_auth(),
        "bootstrapMethods": methods,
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

pub fn authenticate_headers(state: &AppState, headers: &HeaderMap) -> Option<AuthenticatedSession> {
    let now = Utc::now().to_rfc3339();
    let (token, source) = if let Some(b) = parse_bearer(headers) {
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
            if let Some((k, v)) = pair.split_once('=') {
                if k == "wsToken" {
                    if let Some(session_id) = state.auth.consume_or_verify_ws_ticket(v) {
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
                } else if k == "token" && state.config.is_loopback() && state.config.public_url.is_none() {
                    if let Some(expected) = &state.config.auth_token {
                        if v == expected {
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

pub async fn post_bootstrap(
    State(state): State<Arc<AppState>>,
    Json(input): Json<BootstrapInput>,
) -> Response {
    let Some(db_mutex) = &state.db else {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Database unavailable." }))).into_response();
    };
    let now = Utc::now();
    let now_str = now.to_rfc3339();
    let expires = now + Duration::days(30);
    let expires_str = expires.to_rfc3339();

    let (role, subject, label) = {
        let db = db_mutex.lock().unwrap();
        match db.consume_pairing_link(&input.credential, &now_str) {
            Ok(Some(link)) => (link.role, link.subject, link.label),
            Ok(None) => {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": "Invalid bootstrap credential." })),
                )
                    .into_response();
            }
            Err(_) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Failed to validate bootstrap credential." })),
                )
                    .into_response();
            }
        }
    };

    let session_id = generate_session_id();
    let session_row = AuthSessionRow {
        session_id: session_id.clone(),
        subject,
        role: role.clone(),
        method: "browser-session-cookie".to_string(),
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

    let secure_flag = if state.config.public_url.is_some() { "; Secure" } else { "" };
    let cookie = format!(
        "{SESSION_COOKIE_NAME}={session_id}; HttpOnly; Path=/; SameSite=Lax{secure_flag}"
    );
    let mut resp = Json(json!({
        "authenticated": true,
        "role": role,
        "sessionMethod": "browser-session-cookie",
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

pub async fn post_pairing_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Some(sess) = authenticate_headers(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Authentication required." }))).into_response();
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "Trusted request origin required." }))).into_response();
    }
    if sess.role != "owner" {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "Only owner sessions can create pairing credentials." }))).into_response();
    }
    let input: PairingTokenInput = serde_json::from_slice(&body).unwrap_or_default();
    let credential = generate_pairing_credential();
    let id = Uuid::new_v4().to_string();
    let now = Utc::now();
    let expires = now + Duration::minutes(5);
    let role = input.role.unwrap_or_else(|| "client".to_string());
    let row = AuthPairingLinkRow {
        id: id.clone(),
        credential: credential.clone(),
        method: "one-time-token".to_string(),
        role,
        subject: "one-time-token".to_string(),
        label: input.label.clone(),
        created_at: now.to_rfc3339(),
        expires_at: expires.to_rfc3339(),
        consumed_at: None,
        revoked_at: None,
    };
    if let Some(db) = &state.db {
        if db.lock().unwrap().insert_pairing_link(&row).is_err() {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Failed to issue pairing credential." }))).into_response();
        }
    }
    Json(json!({
        "id": id,
        "credential": credential,
        "label": input.label,
        "expiresAt": expires.to_rfc3339(),
    }))
    .into_response()
}

pub async fn post_ws_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = authenticate_headers(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Authentication required." }))).into_response();
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "Trusted request origin required." }))).into_response();
    }
    let (token, expires_at) = state.auth.issue_ws_ticket(&sess.session_id);
    Json(json!({
        "token": token,
        "expiresAt": expires_at,
    }))
    .into_response()
}

pub async fn post_logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = authenticate_headers(&state, &headers) else {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Authentication required." }))).into_response();
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "Trusted request origin required." }))).into_response();
    }
    if let Some(db) = &state.db {
        let _ = db.lock().unwrap().revoke_auth_session(&sess.session_id);
    }
    state.auth.revoke_tickets_for_session(&sess.session_id);
    let secure_flag = if state.config.public_url.is_some() { "; Secure" } else { "" };
    let expired = format!(
        "{SESSION_COOKIE_NAME}=; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; HttpOnly; Path=/; SameSite=Lax{secure_flag}"
    );
    let mut resp = Json(json!({ "ok": true })).into_response();
    if let Ok(hv) = HeaderValue::from_str(&expired) {
        resp.headers_mut().insert(SET_COOKIE, hv);
    }
    resp
}

pub async fn get_clients(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if state.config.requires_auth() && authenticate_headers(&state, &headers).is_none() {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Authentication required." }))).into_response();
    }
    let now = Utc::now().to_rfc3339();
    let clients = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.list_active_auth_sessions(&now).ok())
        .unwrap_or_default();
    Json(json!({ "clients": clients })).into_response()
}
