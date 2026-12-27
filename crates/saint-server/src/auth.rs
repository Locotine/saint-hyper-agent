//! Native Authentication, Session Cookie, Pairing Token, WS Token, and Origin
//! CSRF policy — replaces `apps/server/src/auth/*` and `trustedOrigins.ts`.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    extract::State,
    http::{header::SET_COOKIE, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Duration, Utc};
use rand::{distributions::Alphanumeric, Rng};
use saint_sqlite::repo::{AuthPairingLinkRow, AuthSessionRow};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    config::{is_loopback_host, is_wildcard_host, ServerConfig},
    AppState,
};

pub const SESSION_COOKIE_NAME: &str = "saint_session";
pub const MAX_AUTHENTICATED_CONNECTIONS_PER_SESSION: usize = 8;
const MAX_AUTH_JSON_BODY_BYTES: usize = 16 * 1024;
const PAIRING_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

pub fn session_cookie_name(config: &ServerConfig) -> String {
    if config.mode == "desktop" && config.port > 0 {
        format!("{SESSION_COOKIE_NAME}_{}", config.port)
    } else {
        SESSION_COOKIE_NAME.to_string()
    }
}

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
    pub expires_at: Option<String>,
}

type ActiveSocketList = Vec<(u64, tokio::sync::oneshot::Sender<()>)>;

#[derive(Default)]
pub struct AuthRuntime {
    ws_tickets: Mutex<HashMap<String, WsTicket>>,
    next_conn_id: std::sync::atomic::AtomicU64,
    active_sockets: Mutex<HashMap<String, ActiveSocketList>>,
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
        (
            token,
            expires_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        )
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
        self.close_ws_sessions(session_id);
    }

    pub fn register_ws_session(
        &self,
        session_id: &str,
    ) -> Option<(u64, tokio::sync::oneshot::Receiver<()>)> {
        let mut guard = self.active_sockets.lock().unwrap();
        let list = guard.entry(session_id.to_string()).or_default();
        if list.len() >= MAX_AUTHENTICATED_CONNECTIONS_PER_SESSION {
            return None;
        }
        let conn_id = self
            .next_conn_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let (tx, rx) = tokio::sync::oneshot::channel();
        list.push((conn_id, tx));
        Some((conn_id, rx))
    }

    pub fn unregister_ws_session(&self, session_id: &str, conn_id: u64) {
        let mut guard = self.active_sockets.lock().unwrap();
        if let Some(list) = guard.get_mut(session_id) {
            list.retain(|(id, _)| *id != conn_id);
            if list.is_empty() {
                guard.remove(session_id);
            }
        }
    }

    pub fn is_session_connected(&self, session_id: &str) -> bool {
        self.active_sockets
            .lock()
            .unwrap()
            .get(session_id)
            .is_some_and(|list| !list.is_empty())
    }

    pub fn close_ws_sessions(&self, session_id: &str) {
        let removed = self.active_sockets.lock().unwrap().remove(session_id);
        if let Some(list) = removed {
            for (_, tx) in list {
                let _ = tx.send(());
            }
        }
    }

    pub fn close_other_ws_sessions(&self, keep_session_id: &str) {
        let mut guard = self.active_sockets.lock().unwrap();
        let keys: Vec<String> = guard
            .keys()
            .filter(|k| k.as_str() != keep_session_id)
            .cloned()
            .collect();
        for key in keys {
            if let Some(list) = guard.remove(&key) {
                for (_, tx) in list {
                    let _ = tx.send(());
                }
            }
        }
        drop(guard);
        self.ws_tickets
            .lock()
            .unwrap()
            .retain(|_, v| v.session_id == keep_session_id);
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
    let cookie_name = session_cookie_name(config);
    json!({
        "policy": policy,
        "required": config.requires_auth(),
        "bootstrapMethods": methods,
        "sessionMethods": ["browser-session-cookie", "bearer-session-token"],
        "sessionCookieName": cookie_name,
        "cookieName": cookie_name,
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
        let host_only = if let Some(rest) = host_hdr.strip_prefix('[') {
            rest.split(']').next().unwrap_or(host_hdr)
        } else {
            host_hdr.split(':').next().unwrap_or(host_hdr)
        };
        if is_loopback_host(host_only)
            || is_wildcard_host(&config.host)
            || host_only.eq_ignore_ascii_case(&config.host)
        {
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

/// A trusted `Host` header defends against DNS rebinding: a page on an attacker's
/// domain that resolves to 127.0.0.1 still carries its own `Host`, which must not be
/// treated as the server's own. Returns true only for loopback, the configured bind
/// host, a wildcard bind, or the configured public URL's host.
pub fn is_trusted_host(headers: &HeaderMap, config: &ServerConfig) -> bool {
    let Some(host_hdr) = headers.get("host").and_then(|v| v.to_str().ok()) else {
        // Same-process and native clients send no Host; only network clients do.
        return true;
    };
    let host_only = if let Some(rest) = host_hdr.strip_prefix('[') {
        rest.split(']').next().unwrap_or(host_hdr)
    } else {
        host_hdr.split(':').next().unwrap_or(host_hdr)
    };
    if is_loopback_host(host_only)
        || is_wildcard_host(&config.host)
        || host_only.eq_ignore_ascii_case(&config.host)
    {
        return true;
    }
    if let Some(pub_url) = &config.public_url {
        if let Ok(parsed) = reqwest::Url::parse(pub_url) {
            if parsed
                .host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case(host_only))
            {
                return true;
            }
        }
    }
    false
}

pub fn should_reject_untrusted_host(headers: &HeaderMap, config: &ServerConfig) -> bool {
    !is_trusted_host(headers, config)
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
    let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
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
                        expires_at: None,
                    });
                }
            }
        }
        (b, "bearer")
    } else {
        let cookie_name = session_cookie_name(&state.config);
        let c = parse_cookie(headers, &cookie_name)
            .or_else(|| parse_cookie(headers, SESSION_COOKIE_NAME))?;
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
        expires_at: Some(row.expires_at),
    })
}

/// Authenticate an HTTP request using either headers (`Authorization: Bearer` / session cookie)
/// or a `?token=...` query parameter (used by desktop WebView and remote SSH HTTP uploads/downloads).
pub fn authenticate_request(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Option<AuthenticatedSession> {
    if let Some(sess) = authenticate_headers(state, headers) {
        return Some(sess);
    }
    let q = query?;
    let mut query_token: Option<String> = None;
    for pair in q.split('&') {
        if let Some((raw_k, raw_v)) = pair.split_once('=') {
            let k = percent_decode_query_component(raw_k);
            if k == "token" {
                let v = percent_decode_query_component(raw_v);
                if !v.is_empty() {
                    query_token = Some(v);
                    break;
                }
            }
        }
    }
    if !allows_desktop_bootstrap(&state.config) {
        return None;
    }
    let token = query_token?;
    if let Some(expected) = &state.config.auth_token {
        if token == *expected {
            return Some(AuthenticatedSession {
                session_id: "desktop-bootstrap".to_string(),
                role: "owner".to_string(),
                subject: "desktop-bootstrap".to_string(),
                method: "query-token".to_string(),
                credential_source: "query".to_string(),
                expires_at: None,
            });
        }
    }
    None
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
                        if session_id == "desktop-bootstrap"
                            && allows_desktop_bootstrap(&state.config)
                        {
                            return Ok(Some(AuthenticatedSession {
                                session_id: "desktop-bootstrap".to_string(),
                                role: "owner".to_string(),
                                subject: "desktop-bootstrap".to_string(),
                                method: "bearer-session-token".to_string(),
                                credential_source: "ws-token".to_string(),
                                expires_at: None,
                            }));
                        }
                        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                        if let Some(db) = state.db.as_ref().and_then(|m| m.lock().ok()) {
                            if let Ok(Some(row)) = db.get_active_auth_session(&session_id, &now) {
                                return Ok(Some(AuthenticatedSession {
                                    session_id: row.session_id,
                                    role: row.role,
                                    subject: row.subject,
                                    method: row.method,
                                    credential_source: "ws-token".to_string(),
                                    expires_at: Some(row.expires_at),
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
                                expires_at: None,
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
        created_at: now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        expires_at: expires.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        consumed_at: None,
        revoked_at: None,
    };
    if let Some(db) = state.db.as_ref().and_then(|m| m.lock().ok()) {
        // A link that was not saved cannot be used, so none is shown.
        if let Err(error) = db.insert_pairing_link(&row) {
            tracing::error!(%error, "Could not create the startup pairing link");
            return None;
        }
    }
    let base = state.config.public_url.clone().unwrap_or_else(|| {
        if is_wildcard_host(&state.config.host) {
            format!("http://localhost:{}", state.config.port)
        } else {
            format!("http://{}:{}", state.config.host, state.config.port)
        }
    });
    Some(format!(
        "{}/pair#token={credential}",
        base.trim_end_matches('/')
    ))
}

// ---------------------------------------------------------------------------
// HTTP Handlers (`/api/auth/*`)
// ---------------------------------------------------------------------------

pub async fn get_session(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let descriptor = auth_descriptor(&state.config);
    let mut resp = if let Some(sess) = authenticate_headers(&state, &headers) {
        let mut body = json!({
            "authenticated": true,
            "auth": descriptor,
            "role": sess.role,
            "sessionMethod": sess.method,
        });
        if let Some(exp) = sess.expires_at {
            body["expiresAt"] = Value::String(exp);
        }
        Json(body).into_response()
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

fn parse_client_metadata(
    headers: &HeaderMap,
) -> (
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
) {
    let ip = headers
        .get("x-forwarded-for")
        .or_else(|| headers.get("x-real-ip"))
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let ua_lc = ua.as_deref().unwrap_or("").to_ascii_lowercase();
    let device_type = if ua_lc.contains("ipad") || ua_lc.contains("tablet") {
        "tablet"
    } else if ua_lc.contains("mobile") || ua_lc.contains("iphone") || ua_lc.contains("android") {
        "mobile"
    } else if ua_lc.contains("bot") || ua_lc.contains("curl") {
        "bot"
    } else {
        "desktop"
    }
    .to_string();
    let os = if ua_lc.contains("windows") {
        Some("Windows".to_string())
    } else if ua_lc.contains("mac os") || ua_lc.contains("macintosh") {
        Some("macOS".to_string())
    } else if ua_lc.contains("linux") {
        Some("Linux".to_string())
    } else if ua_lc.contains("iphone") || ua_lc.contains("ipad") {
        Some("iOS".to_string())
    } else if ua_lc.contains("android") {
        Some("Android".to_string())
    } else {
        None
    };
    let browser = if ua_lc.contains("edg/") {
        Some("Edge".to_string())
    } else if ua_lc.contains("chrome/") || ua_lc.contains("chromium/") {
        Some("Chrome".to_string())
    } else if ua_lc.contains("firefox/") {
        Some("Firefox".to_string())
    } else if ua_lc.contains("safari/") {
        Some("Safari".to_string())
    } else {
        None
    };
    (ip, ua, device_type, os, browser)
}

pub async fn post_bootstrap(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(input): Json<BootstrapInput>,
) -> Response {
    let mut resp = post_bootstrap_inner(&state, &headers, &input.credential, false);
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn post_bootstrap_bearer(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(input): Json<BootstrapInput>,
) -> Response {
    let mut resp = post_bootstrap_inner(&state, &headers, &input.credential, true);
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

fn post_bootstrap_inner(
    state: &AppState,
    headers: &HeaderMap,
    credential: &str,
    bearer: bool,
) -> Response {
    let Some(db_mutex) = &state.db else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Database unavailable." })),
        )
            .into_response();
    };
    let now = Utc::now();
    let now_str = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let expires = now + Duration::days(30);
    let expires_str = expires.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

    let (role, subject, label) = match consume_bootstrap_grant(state, credential, &now_str) {
        Ok(grant) => grant,
        Err((status, msg)) => return (status, Json(json!({ "error": msg }))).into_response(),
    };

    let (client_ip, client_ua, client_device_type, client_os, client_browser) =
        parse_client_metadata(headers);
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
        client_ip_address: client_ip,
        client_user_agent: client_ua,
        client_device_type,
        client_os,
        client_browser,
        issued_at: now_str,
        expires_at: expires_str.clone(),
        last_connected_at: None,
        revoked_at: None,
    };
    if db_mutex
        .lock()
        .unwrap()
        .insert_auth_session(&session_row)
        .is_err()
    {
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
    let cookie_name = session_cookie_name(&state.config);
    let expires_http = expires.format("%a, %d %b %Y %H:%M:%S GMT");
    let cookie = format!(
        "{cookie_name}={session_id}; HttpOnly; Path=/; SameSite=Lax; Expires={expires_http}{secure_flag}"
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
        return error_with_cors(
            StatusCode::UNAUTHORIZED,
            "Authentication required.",
            &headers,
        );
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return error_with_cors(
            StatusCode::FORBIDDEN,
            "Trusted request origin required.",
            &headers,
        );
    }
    if sess.role != "owner" {
        return error_with_cors(
            StatusCode::FORBIDDEN,
            "Only owner sessions can create pairing credentials.",
            &headers,
        );
    }
    if body.len() > MAX_AUTH_JSON_BODY_BYTES {
        return error_with_cors(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Auth payload exceeds 16 KiB limit.",
            &headers,
        );
    }
    let input: PairingTokenInput = if body.is_empty() {
        PairingTokenInput::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => {
                return error_with_cors(StatusCode::BAD_REQUEST, "Invalid JSON payload.", &headers)
            }
        }
    };
    let credential = generate_pairing_credential();
    let id = Uuid::new_v4().to_string();
    let now = Utc::now();
    let expires = now + Duration::minutes(5);
    // Pairing tokens created by owners always grant `client` role (never caller-chosen `owner`).
    let role = "client".to_string();
    let clean_label = input.label.filter(|s| !s.trim().is_empty());
    let row = AuthPairingLinkRow {
        id: id.clone(),
        credential: credential.clone(),
        method: "one-time-token".to_string(),
        role,
        subject: "one-time-token".to_string(),
        label: clean_label.clone(),
        created_at: now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        expires_at: expires.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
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
        "expiresAt": expires.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    });
    if let Some(label) = clean_label {
        payload["label"] = Value::String(label);
    }
    let mut resp = Json(payload).into_response();
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn post_ws_token(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Some(sess) = authenticate_headers(&state, &headers) else {
        return error_with_cors(
            StatusCode::UNAUTHORIZED,
            "Authentication required.",
            &headers,
        );
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return error_with_cors(
            StatusCode::FORBIDDEN,
            "Trusted request origin required.",
            &headers,
        );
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

pub async fn post_logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Some(sess) = authenticate_headers(&state, &headers) else {
        return error_with_cors(
            StatusCode::UNAUTHORIZED,
            "Authentication required.",
            &headers,
        );
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return error_with_cors(
            StatusCode::FORBIDDEN,
            "Trusted request origin required.",
            &headers,
        );
    }
    if let Some(db) = &state.db {
        let revoked = db.lock().unwrap().revoke_auth_session(&sess.session_id);
        if let Err(error) = revoked {
            return database_error(&error, &headers);
        }
    }
    state.auth.revoke_tickets_for_session(&sess.session_id);
    let secure_flag = cookie_secure_flag(&state.config);
    let cookie_name = session_cookie_name(&state.config);
    let expired = format!(
        "{cookie_name}=; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; HttpOnly; Path=/; SameSite=Lax{secure_flag}"
    );
    let mut resp = Json(json!({ "ok": true, "revoked": true })).into_response();
    if let Ok(hv) = HeaderValue::from_str(&expired) {
        resp.headers_mut().insert(SET_COOKIE, hv);
    }
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn get_pairing_links(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if state.config.requires_auth() {
        let Some(sess) = authenticate_headers(&state, &headers) else {
            return error_with_cors(
                StatusCode::UNAUTHORIZED,
                "Authentication required.",
                &headers,
            );
        };
        if sess.role != "owner" {
            return error_with_cors(
                StatusCode::FORBIDDEN,
                "Only owner sessions can view pairing credentials.",
                &headers,
            );
        }
    }
    let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let rows = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.list_active_pairing_links(&now).ok())
        .unwrap_or_default();
    let links: Vec<Value> = rows
        .into_iter()
        .filter(|row| row.role == "client" && row.subject != "owner-bootstrap")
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

/// Access that could not be revoked still works, so the answer must not read as done.
fn database_error(error: &dyn std::fmt::Display, headers: &HeaderMap) -> Response {
    tracing::error!(%error, "Could not change who has access");
    error_with_cors(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Saint could not save the change. Try again.",
        headers,
    )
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
        return error_with_cors(
            StatusCode::UNAUTHORIZED,
            "Authentication required.",
            &headers,
        );
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return error_with_cors(
            StatusCode::FORBIDDEN,
            "Trusted request origin required.",
            &headers,
        );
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
        .map(|db| db.lock().unwrap().revoke_pairing_link(&input.id))
        .unwrap_or(Ok(false));
    let revoked = match revoked {
        Ok(revoked) => revoked,
        Err(error) => return database_error(&error, &headers),
    };
    let mut resp = Json(json!({ "revoked": revoked })).into_response();
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}

pub async fn get_clients(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let current_session = authenticate_headers(&state, &headers);
    if state.config.requires_auth() {
        let Some(ref sess) = current_session else {
            return error_with_cors(
                StatusCode::UNAUTHORIZED,
                "Authentication required.",
                &headers,
            );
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
    let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let rows = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.list_active_auth_sessions(&now).ok())
        .unwrap_or_default();
    let mut clients: Vec<Value> = rows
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
            let is_current = current_id == Some(row.session_id.as_str());
            let is_connected = is_current || state.auth.is_session_connected(&row.session_id);
            json!({
                "sessionId": row.session_id,
                "subject": row.subject,
                "role": row.role,
                "method": row.method,
                "client": meta,
                "issuedAt": row.issued_at,
                "expiresAt": row.expires_at,
                "lastConnectedAt": row.last_connected_at,
                "connected": is_connected,
                "current": is_current,
            })
        })
        .collect();
    clients.sort_by(|a, b| {
        let a_cur = a["current"].as_bool().unwrap_or(false);
        let b_cur = b["current"].as_bool().unwrap_or(false);
        b_cur
            .cmp(&a_cur)
            .then_with(|| {
                b["connected"]
                    .as_bool()
                    .unwrap_or(false)
                    .cmp(&a["connected"].as_bool().unwrap_or(false))
            })
            .then_with(|| {
                b["issuedAt"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(a["issuedAt"].as_str().unwrap_or(""))
            })
    });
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
        return error_with_cors(
            StatusCode::UNAUTHORIZED,
            "Authentication required.",
            &headers,
        );
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return error_with_cors(
            StatusCode::FORBIDDEN,
            "Trusted request origin required.",
            &headers,
        );
    }
    if sess.role != "owner" {
        return error_with_cors(
            StatusCode::FORBIDDEN,
            "Only owner sessions can revoke client sessions.",
            &headers,
        );
    }
    if input.session_id == sess.session_id {
        return error_with_cors(
            StatusCode::FORBIDDEN,
            "Cannot revoke the current active session.",
            &headers,
        );
    }
    let revoked = state
        .db
        .as_ref()
        .map(|db| db.lock().unwrap().revoke_auth_session(&input.session_id))
        .unwrap_or(Ok(false));
    let revoked = match revoked {
        Ok(revoked) => revoked,
        Err(error) => return database_error(&error, &headers),
    };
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
        return error_with_cors(
            StatusCode::UNAUTHORIZED,
            "Authentication required.",
            &headers,
        );
    };
    if should_reject_mutation_origin(&headers, &state.config, &sess.credential_source) {
        return error_with_cors(
            StatusCode::FORBIDDEN,
            "Trusted request origin required.",
            &headers,
        );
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
        .map(|db| {
            let db = db.lock().unwrap();
            db.revoke_other_auth_sessions(&sess.session_id)
        })
        .unwrap_or(Ok(0));
    let count = match count {
        Ok(count) => count,
        Err(error) => return database_error(&error, &headers),
    };
    state.auth.close_other_ws_sessions(&sess.session_id);
    let mut resp = Json(json!({ "revokedCount": count })).into_response();
    crate::http_native::attach_dev_cors_headers(&mut resp, &headers);
    resp
}
