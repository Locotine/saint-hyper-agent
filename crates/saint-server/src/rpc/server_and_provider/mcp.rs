use super::{mcp_connector_list, RpcError};
use reqwest::{Client, Url};
use serde_json::{json, Value};
use std::{net::IpAddr, path::Path, time::Duration};

fn invalid() -> RpcError {
    RpcError::with_code("Expected a public HTTPS MCP server URL.", "INVALID_INPUT")
}

pub(crate) mod oauth;

// Public preset targets from packages/shared/src/mcpConnectors.ts.
const PRESETS: &[(&str, &str, &str)] = &[
    ("supabase", "Supabase", "https://mcp.supabase.com/mcp"),
    ("vercel", "Vercel", "https://mcp.vercel.com/"),
    ("workos", "WorkOS", "https://mcp.workos.com/mcp"),
    ("convex", "Convex", "https://mcp.convex.dev/mcp"),
    (
        "cloudflare",
        "Cloudflare",
        "https://bindings.mcp.cloudflare.com/mcp",
    ),
    ("slack", "Slack", "https://mcp.slack.com/mcp"),
    ("linear", "Linear", "https://mcp.linear.app/mcp"),
    ("notion", "Notion", "https://mcp.notion.com/mcp"),
    ("sentry", "Sentry", "https://mcp.sentry.dev/mcp"),
    ("stripe", "Stripe", "https://mcp.stripe.com/"),
    ("neon", "Neon", "https://mcp.neon.tech/mcp"),
    ("atlassian", "Atlassian", "https://mcp.atlassian.com/v1/mcp"),
    ("todoist", "Todoist", "https://ai.todoist.net/mcp"),
    ("posthog", "PostHog", "https://mcp.posthog.com/mcp"),
    ("netlify", "Netlify", "https://netlify-mcp.netlify.app/mcp"),
    ("railway", "Railway", "https://mcp.railway.com/"),
    ("prisma", "Prisma", "https://mcp.prisma.io/mcp"),
    ("huggingface", "Hugging Face", "https://huggingface.co/mcp"),
];

fn target(input: &Value) -> Result<(Url, String), RpcError> {
    if let Some(id) = input.get("presetId") {
        if input.get("url").is_some() {
            return Err(invalid());
        }
        let (_, name, url) = PRESETS
            .iter()
            .find(|p| id == p.0)
            .ok_or_else(|| RpcError::new("This connector is not available."))?;
        return Ok((Url::parse(url).map_err(|_| invalid())?, name.to_string()));
    }
    let raw = input["url"]
        .as_str()
        .filter(|v| v.len() <= 2048)
        .ok_or_else(invalid)?;
    let mut url = Url::parse(raw.trim()).map_err(|_| invalid())?;
    url.set_fragment(None);
    if url.scheme() != "https" {
        return Err(RpcError::new("The URL must start with https://."));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(RpcError::new(
            "Remove the user name or password from the URL.",
        ));
    }
    let host = url
        .domain()
        .filter(|h| h.contains('.') && !h.ends_with('.'))
        .ok_or_else(invalid)?;
    if let Some(p) = PRESETS.iter().find(|p| url.as_str() == p.2) {
        return Ok((url, p.1.to_string()));
    }
    let fallback = ["api.", "www.", "mcp."]
        .iter()
        .find_map(|p| host.strip_prefix(p))
        .unwrap_or(host);
    let name = match input.get("name") {
        None => fallback.chars().take(60).collect(),
        Some(n) => n
            .as_str()
            .map(str::trim)
            .filter(|n| !n.is_empty() && n.chars().count() <= 60)
            .ok_or_else(|| RpcError::new("Invalid connector name."))?
            .to_owned(),
    };
    Ok((url, name))
}

// Pin the validated addresses for the entire request, including session cleanup.
fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !v.is_private()
                && !v.is_loopback()
                && !v.is_link_local()
                && !v.is_documentation()
                && v.octets() != [168, 63, 129, 16]
                && a != 0
                && a < 224
                && !matches!(
                    (a, b, c),
                    (100, 64..=127, _) | (192, 0, 0) | (192, 88, 99) | (198, 18..=19, _)
                )
        }
        IpAddr::V6(v) => {
            let [a, b, ..] = v.segments();
            (0x2000..=0x3fff).contains(&a)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0xfff)
                )
        }
    }
}

fn initialized(answer: &Value) -> bool {
    let r = &answer["result"];
    answer["jsonrpc"] == "2.0"
        && answer["id"] == 0
        && answer.get("error").is_none()
        && r["protocolVersion"].is_string()
        && r["capabilities"].is_object()
        && r["serverInfo"]["name"].is_string()
        && r["serverInfo"]["version"].is_string()
}

pub(crate) async fn pinned_client(url: &Url) -> Result<Client, RpcError> {
    let failed = || RpcError::new("Could not initialize the remote MCP server.");
    let host = url.domain().ok_or_else(invalid)?;
    let addresses: Vec<_> =
        tokio::net::lookup_host((host, url.port_or_known_default().ok_or_else(invalid)?))
            .await
            .map_err(|_| failed())?
            .collect();
    if addresses.is_empty() || !addresses.iter().all(|a| public(a.ip())) {
        return Err(invalid());
    }
    let client = Client::builder()
        .no_proxy()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, &addresses)
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(|_| failed())?;
    Ok(client)
}

async fn probe(url: &Url) -> Result<Option<String>, RpcError> {
    initialize(pinned_client(url).await?, url).await
}

async fn initialize(client: Client, url: &Url) -> Result<Option<String>, RpcError> {
    let failed = || RpcError::new("The server did not return a valid MCP initialize response.");
    let mut response = client
        .post(url.clone())
        .header("accept", "application/json, text/event-stream")
        .json(
            &json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
                "protocolVersion":"2025-06-18","capabilities":{},
                "clientInfo":{"name":"Saint","version":env!("CARGO_PKG_VERSION")}
            }}),
        )
        .send()
        .await
        .map_err(|_| failed())?;
    if response.status() == 401 {
        return Ok(Some(
            response
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned(),
        ));
    }
    if !response.status().is_success() {
        return Err(failed());
    }
    if let Some(session) = response.headers().get("mcp-session-id").cloned() {
        let cleanup = client
            .delete(url.clone())
            .header("mcp-session-id", session)
            .header("mcp-protocol-version", "2025-06-18");
        tokio::spawn(async move {
            if cleanup.send().await.is_err() {
                tracing::warn!("MCP probe session cleanup failed");
            }
        });
    }
    let sse = match response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(str::trim)
    {
        Some("application/json") => false,
        Some("text/event-stream") => true,
        _ => return Err(failed()),
    };
    let mut data = Vec::new();
    let mut scanned = 0;
    let mut start = 0;
    let mut event = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| failed())? {
        if data.len() + chunk.len() > 1024 * 1024 {
            return Err(failed());
        }
        data.extend_from_slice(&chunk);
        if !sse {
            continue;
        }
        while scanned < data.len() {
            scanned += 1;
            if data[scanned - 1] != b'\n' {
                continue;
            }
            let line = &data[start..scanned - 1];
            start = scanned;
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if let Some(value) = line.strip_prefix(b"data:") {
                event.extend_from_slice(value);
                event.push(b'\n');
            } else if line.is_empty() && !event.is_empty() {
                if serde_json::from_slice(&event).is_ok_and(|v| initialized(&v)) {
                    return Ok(None);
                }
                event.clear();
            }
        }
    }
    if serde_json::from_slice(if sse { &event } else { &data }).is_ok_and(|v| initialized(&v)) {
        Ok(None)
    } else {
        Err(failed())
    }
}

fn server_name(name: &str, entries: &[Value]) -> String {
    let mut slug = crate::rpc::orchestration::ascii_words(name).join("_");
    if slug.starts_with("saint") {
        slug.insert_str(0, "custom_");
    }
    if !slug.starts_with(|c: char| c.is_ascii_lowercase()) {
        slug.insert_str(0, "mcp_");
    }
    slug.truncate(24);
    let slug = slug.trim_end_matches('_');
    let mut candidate = format!("{slug}_connector");
    let mut n = 2;
    while entries.iter().any(|c| c["serverName"] == candidate) {
        candidate = format!("{slug}_{n}_connector");
        n += 1;
    }
    candidate
}

enum Change {
    Connect(Url, String, Option<Value>),
    Tokens(String, Option<Value>),
    Disconnect(String),
}

pub(super) async fn change(
    state: &AppState,
    method: &str,
    input: &Value,
) -> Result<Value, RpcError> {
    let change = if method == "server.connectMcpConnector" {
        let (url, name) = target(input)?;
        let challenge = tokio::time::timeout(Duration::from_secs(20), probe(&url))
            .await
            .map_err(|_| RpcError::new("MCP server timed out."))??;
        let existing = oauth::find(state, "url", url.as_str()).await?;
        if challenge.is_some() || existing["authKind"] == "oauth" {
            return oauth::begin(
                state,
                url,
                name,
                input,
                challenge.as_deref().unwrap_or_default(),
                existing,
            )
            .await;
        }
        Change::Connect(url, name, None)
    } else {
        let id = input["connectorId"]
            .as_str()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| RpcError::with_code("Missing connectorId.", "INVALID_INPUT"))?;
        return oauth::disconnect(state, id).await;
    };
    let _guard = state.mcp_oauth.updates.lock().await;
    save(state, change).await
}

async fn save(state: &AppState, change: Change) -> Result<Value, RpcError> {
    let path = store_path(state)
        .ok_or_else(|| RpcError::new("Connectors are not available on this server."))?;
    tokio::task::spawn_blocking(move || commit(&path, change))
        .await
        .map_err(|_| RpcError::new("Connector store task failed."))?
}

fn commit(path: &Path, change: Change) -> Result<Value, RpcError> {
    static WRITES: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let failed = || RpcError::new("Cannot update saved connectors.");
    let _lock = WRITES.lock().map_err(|_| failed())?;
    #[cfg(unix)]
    let dir = path.parent().ok_or_else(failed)?;
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return Err(failed()),
    };
    let visible = mcp_connector_list(&bytes)?;
    let visible = visible.as_array().ok_or_else(failed)?;
    let mut doc: Value = if bytes.is_empty() {
        json!({"version":1,"connectors":[]})
    } else {
        serde_json::from_slice(&bytes).map_err(|_| failed())?
    };
    let entries = doc["connectors"].as_array_mut().ok_or_else(failed)?;
    let result = match change {
        Change::Disconnect(id) => {
            if !visible.iter().any(|v| v["connectorId"] == id) {
                return Ok(json!({"disconnected":false}));
            }
            let index = entries
                .iter()
                .position(|v| v["connectorId"] == id)
                .ok_or_else(failed)?;
            entries.remove(index);
            json!({"disconnected":true})
        }
        Change::Tokens(id, auth) => {
            let entry = entries
                .iter_mut()
                .find(|v| v["connectorId"] == id && v["authKind"] == "oauth")
                .ok_or_else(failed)?;
            if let Some(auth) = auth {
                entry["oauth"] = auth;
                entry["status"] = json!("connected");
            } else {
                entry["status"] = json!("needs-auth");
                entry["updatedAt"] =
                    json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            }
            Value::Null
        }
        Change::Connect(url, name, auth) => {
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let url = url.as_str();
            let preset = PRESETS.iter().find(|p| p.2 == url).map(|p| p.0);
            let index = if let Some(i) = entries.iter().position(|v| v["url"] == url) {
                if !visible
                    .iter()
                    .any(|v| v["connectorId"] == entries[i]["connectorId"])
                {
                    return Err(failed());
                }
                if auth.is_none() && entries[i]["authKind"] != "none" {
                    return Err(RpcError::new("Reconnect this connector with OAuth."));
                }
                i
            } else {
                if visible.len() >= 30 {
                    return Err(RpcError::new("You can connect up to 30 connectors."));
                }
                entries.push(
                    json!({"connectorId":format!("mcp_conn_{}",uuid::Uuid::new_v4()),
                    "serverName":server_name(preset.unwrap_or(&name),entries),"presetId":preset,"createdAt":now,
                    "authKind":"none","url":url,"oauth":null}),
                );
                entries.len() - 1
            };
            entries[index]["name"] = json!(name);
            if let Some(auth) = auth {
                entries[index]["authKind"] = json!("oauth");
                entries[index]["oauth"] = auth;
            }
            entries[index]["updatedAt"] = json!(now);
            entries[index]["status"] = json!("connected");
            let id = entries[index]["connectorId"].clone();
            let encoded = serde_json::to_vec(&doc).map_err(|_| failed())?;
            let public = mcp_connector_list(&encoded)?;
            let connector = public
                .as_array()
                .and_then(|a| a.iter().find(|v| v["connectorId"] == id))
                .ok_or_else(failed)?;
            json!({"authorizationUrl":null,"connector":connector})
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|_| failed())?;
        if std::fs::metadata(dir)
            .map_err(|_| failed())?
            .permissions()
            .mode()
            & 0o077
            != 0
        {
            return Err(failed());
        }
    }
    crate::keybindings::write_file_atomically(
        path,
        &serde_json::to_vec(&doc).map_err(|_| failed())?,
    )
    .map_err(|_| failed())?;
    Ok(result)
}

use crate::AppState;
use axum::{
    body::{Body, Bytes},
    extract::{Path as RoutePath, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use std::sync::Arc;

/// Whether connectors work here: on the user's own computer, or on a host for the desktop this
/// state acts for (see [`for_desktop`]).
pub(super) fn available(state: &AppState) -> bool {
    state.config.is_loopback() && state.config.public_url.is_none() && store_path(state).is_some()
}

/// The state that acts for one desktop's connectors on a host that serves several. Without a
/// desktop such a host has no connectors.
pub(crate) fn for_desktop(state: &AppState, desktop: Option<&str>) -> AppState {
    AppState {
        connector_desktop: desktop.map(Arc::from),
        ..state.clone()
    }
}

/// [`for_desktop`] with the desktop that owns a thread.
pub(crate) fn for_thread(state: &AppState, thread_id: Option<&str>) -> AppState {
    let desktop = thread_id.and_then(|id| crate::client_access::desktop_of_thread(state, id));
    for_desktop(state, desktop.as_deref())
}

/// The saved connectors: one file, and on a host one for each desktop.
pub(super) fn store_path(state: &AppState) -> Option<std::path::PathBuf> {
    let secrets = state.config.state_dir.join("secrets");
    if !state.config.client_scoped {
        return Some(secrets.join("mcp-connectors.bin"));
    }
    let desktop = state.connector_desktop.as_deref()?;
    let safe = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-');
    ((1..=128).contains(&desktop.len()) && desktop.bytes().all(safe))
        .then(|| secrets.join(format!("mcp-connectors.{desktop}.bin")))
}

fn registrations(state: &AppState) -> Vec<(String, String, Url)> {
    if !available(state) {
        return vec![];
    }
    let Some(path) = store_path(state) else {
        return vec![];
    };
    let Ok(bytes) = std::fs::read(path) else {
        return vec![];
    };
    let Ok(list) = mcp_connector_list(&bytes) else {
        return vec![];
    };
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            if entry["status"] != "connected" {
                return None;
            }
            let id = entry["connectorId"].as_str()?;
            let name = entry["serverName"].as_str()?;
            if !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
                || !name.ends_with("_connector")
                || name.starts_with("saint")
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
            {
                return None;
            }
            let (url, _) = target(&json!({"url":entry["url"]})).ok()?;
            Some((name.into(), id.into(), url))
        })
        .collect()
}

/// The MCP Hub, with the servers the user shares now.
pub(super) fn hub<'a>(state: &'a AppState, economy: &Value) -> &'a crate::mcp_hub::McpHub {
    let shared: Vec<String> = economy["hubShared"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|line| Some(line.as_str()?.to_string()))
        .collect();
    state.mcp_hub.set_shared(&shared);
    &state.mcp_hub
}

pub(crate) fn endpoints(state: &AppState) -> Vec<(String, String)> {
    connector_ids(state)
        .into_iter()
        .map(|(name, id)| {
            (
                name,
                format!(
                    "http://127.0.0.1:{}/api/mcp/connectors/{id}",
                    state.config.port
                ),
            )
        })
        .collect()
}

/// `(server name, connector id)` of every connected or shared server. A host shares no servers:
/// they are its owner's, not a desktop's.
pub(crate) fn connector_ids(state: &AppState) -> Vec<(String, String)> {
    if !available(state) {
        return vec![];
    }
    let connected = registrations(state)
        .into_iter()
        .map(|(name, id, _)| (name, id));
    if state.config.client_scoped {
        return connected.collect();
    }
    connected
        .chain(hub(state, &super::economy_settings(state)).connector_ids())
        .collect()
}

/// Answers from a shared server's process.
async fn forward_to_hub(
    state: &AppState,
    id: &str,
    token: &str,
    method: Method,
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<Response, StatusCode> {
    let body: Option<Value> = if method == Method::DELETE {
        None
    } else {
        Some(serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)?)
    };
    let session = headers.get("mcp-session-id").and_then(|v| v.to_str().ok());
    let reply = hub(state, &super::economy_settings(state))
        .forward(id, token, session.map(str::to_string), body.as_ref())
        .await
        .ok_or(StatusCode::NOT_FOUND)?;
    let mut response = Response::builder().status(reply.status);
    if let Some(session) = reply.session_id {
        response = response.header("mcp-session-id", session);
    }
    let body = match reply.body {
        Some(body) => {
            response = response.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    response
        .body(body)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// The environment variable that carries the gateway token to Codex.
pub(crate) const CODEX_GATEWAY_TOKEN_ENV: &str = "SAINT_AGENT_GATEWAY_TOKEN";

/// The Saint gateway's MCP server name in every provider's config (TypeScript
/// `SAINT_MCP_SERVER_NAME`), so Claude names its tools `mcp__saint__*`.
pub(crate) const SAINT_MCP_SERVER_NAME: &str = "saint";

/// Keeps the gateway token out of the shell commands Codex runs (TypeScript
/// `buildCodexMcpConfigToml` adds `[shell_environment_policy] exclude`). Codex defaults to
/// `ignore_default_excludes = true`, so its built-in `*TOKEN*` filter is off and workspace
/// commands would inherit the token. A `-c` override replaces the configured list, so the
/// user's own `shell_environment_policy.exclude` entries in `config.toml` are kept.
pub(crate) fn exclude_gateway_token_from_codex_shells(
    cmd: &mut tokio::process::Command,
    codex_home: &std::path::Path,
) {
    let mut exclude = codex_shell_excludes(codex_home);
    if !exclude.iter().any(|name| name == CODEX_GATEWAY_TOKEN_ENV) {
        exclude.push(CODEX_GATEWAY_TOKEN_ENV.to_string());
    }
    cmd.args([
        "-c".to_string(),
        format!(
            "shell_environment_policy.exclude={}",
            serde_json::to_string(&exclude).unwrap_or_default()
        ),
    ]);
}

/// `shell_environment_policy.exclude` from the Codex home's `config.toml`, if any.
fn codex_shell_excludes(codex_home: &std::path::Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(codex_home.join("config.toml")) else {
        return Vec::new();
    };
    let Ok(document) = text.parse::<toml_edit::DocumentMut>() else {
        return Vec::new();
    };
    document
        .get("shell_environment_policy")
        .and_then(|policy| policy.get("exclude"))
        .and_then(|exclude| exclude.as_array())
        .map(|array| {
            array
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// How long a provider may wait for one tool. Claude Code gives up after a minute when nothing
/// says otherwise, while a check may run for five and a question to the user stays open for five
/// and a half.
pub(crate) const TOOL_CALL_LIMIT: Duration = Duration::from_secs(360);

/// Gives Codex the Saint gateway and the connectors.
pub(crate) fn configure_codex(
    cmd: &mut tokio::process::Command,
    saint_url: &str,
    connectors: &[(String, String)],
) {
    let connectors = connectors
        .iter()
        .map(|(name, url)| (name.as_str(), url.as_str()));
    for (name, url) in std::iter::once(("saint", saint_url)).chain(connectors) {
        let server = format!("mcp_servers.{name}");
        let seconds = TOOL_CALL_LIMIT.as_secs();
        cmd.args([
            "-c",
            &format!("{server}.url=\"{url}\""),
            "-c",
            &format!("{server}.bearer_token_env_var=\"{CODEX_GATEWAY_TOKEN_ENV}\""),
            "-c",
            &format!("{server}.tool_timeout_sec={seconds}"),
        ]);
    }
}

pub(crate) async fn forward(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StatusCode> {
    if headers.contains_key("origin") {
        return Err(StatusCode::FORBIDDEN);
    }
    let token = crate::fast_tools_mcp::bearer_token(&headers).unwrap_or_default();
    let state = for_token(&state, token)?;
    if !available(&state) {
        return Err(StatusCode::FORBIDDEN);
    }
    let authorize = || authorize_connector(&state, &id, &headers);
    forward_authorized(&state, &id, token, method, &headers, body, &authorize).await
}

/// [`for_desktop`] with the desktop whose session holds `token`.
fn for_token(state: &AppState, token: &str) -> Result<AppState, StatusCode> {
    let grants = state
        .fast_tools_grants
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let desktop = grants.get(token).and_then(|grant| grant.desktop.clone());
    drop(grants);
    Ok(for_desktop(state, desktop.as_deref()))
}

/// Whether the session that sends a connector request may still do so, checked again before
/// every step that reaches the network.
type Authorize<'a> = dyn Fn() -> Result<(), StatusCode> + Send + Sync + 'a;

async fn forward_authorized(
    state: &AppState,
    id: &str,
    token: &str,
    method: Method,
    headers: &HeaderMap,
    body: Bytes,
    authorize: &Authorize<'_>,
) -> Result<Response, StatusCode> {
    authorize()?;
    if id.starts_with(crate::mcp_hub::ID_PREFIX) {
        return forward_to_hub(state, id, token, method, headers, &body).await;
    }
    let active = reserve_request().await?;
    authorize()?;
    let entry = oauth::find(state, "connectorId", id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if entry.is_null() {
        return Err(StatusCode::NOT_FOUND);
    }
    if entry["status"] == "needs-auth" {
        return reconnect(&body);
    }
    let (url, _) = target(&json!({"url":entry["url"]})).map_err(|_| StatusCode::BAD_GATEWAY)?;
    let client = tokio::time::timeout(Duration::from_secs(15), pinned_client(&url))
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    authorize()?;
    let result = relay(
        client,
        url,
        method,
        headers.clone(),
        body.clone(),
        active,
        Some((state, id, authorize)),
    )
    .await;
    if matches!(result, Err(StatusCode::UNAUTHORIZED))
        || result
            .as_ref()
            .is_ok_and(|r| r.status() == StatusCode::UNAUTHORIZED)
    {
        authorize()?;
        return reconnect(&body);
    }
    result
}

// A remote 401 must not start OAuth against the local gateway.
fn reconnect(body: &Bytes) -> Result<Response, StatusCode> {
    use axum::response::IntoResponse;
    if body.is_empty() {
        return Ok(StatusCode::ACCEPTED.into_response());
    }
    let input: Value = serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let requests = input
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(&input));
    let mut errors:Vec<_>=requests.iter().filter(|v|v["method"].is_string() && !v["id"].is_null()).map(|v|
        json!({"jsonrpc":"2.0","id":v["id"],"error":{"code":-32001,"message":"Reconnect this server in Saint under Settings → Connectors."}})).collect();
    if errors.is_empty() {
        return Ok(StatusCode::ACCEPTED.into_response());
    }
    Ok(axum::Json(if input.is_array() {
        Value::Array(errors)
    } else {
        errors.remove(0)
    })
    .into_response())
}

fn authorize_connector(state: &AppState, id: &str, headers: &HeaderMap) -> Result<(), StatusCode> {
    let endpoint = format!(
        "http://127.0.0.1:{}/api/mcp/connectors/{id}",
        state.config.port
    );
    let allowed = state
        .fast_tools_grants
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .iter()
        .any(|(token, grant)| {
            grant.writable
                && crate::fast_tools_mcp::authorize_request(headers, token)
                && grant.connectors.iter().any(|(_, url)| url == &endpoint)
        });
    if !allowed {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(())
}

/// Connector requests a Code Mode snippet makes with a session's gateway token. The token may
/// reach the connectors that were connected when it was minted, until its turn ends.
pub(crate) struct SessionUpstream<'a> {
    pub state: &'a Arc<AppState>,
    pub token: &'a str,
}

impl crate::agent_gateway::code_mode::Upstream for SessionUpstream<'_> {
    fn send<'a>(
        &'a self,
        connector_id: &'a str,
        session_id: Option<String>,
        body: Value,
    ) -> crate::agent_gateway::code_mode::UpstreamFuture<'a> {
        Box::pin(async move {
            let failed = |status| format!("Connector request failed: HTTP {status}.");
            let state = &for_token(self.state, self.token).map_err(failed)?;
            let authorize = || {
                let grants = state.fast_tools_grants.lock();
                let grants = grants.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                let granted = grants.get(self.token).is_some_and(|grant| {
                    grant
                        .code_mode_connectors
                        .iter()
                        .any(|(_, id)| id == connector_id)
                });
                if granted && available(state) {
                    Ok(())
                } else {
                    Err(StatusCode::UNAUTHORIZED)
                }
            };
            let mut headers = HeaderMap::new();
            headers.insert("mcp-protocol-version", "2025-06-18".parse().unwrap());
            if let Some(session) = session_id.and_then(|id| id.parse().ok()) {
                headers.insert("mcp-session-id", session);
            }
            let request_id = body["id"].clone();
            let body = Bytes::from(body.to_string());
            let response = forward_authorized(
                state,
                connector_id,
                self.token,
                Method::POST,
                &headers,
                body,
                &authorize,
            )
            .await
            .map_err(failed)?;
            read_reply(response, &request_id).await
        })
    }
}

/// Reads a connector's answer: a JSON body, or the event of an SSE stream that answers
/// `request_id`. A stream the server keeps open is not read past that event.
async fn read_reply(
    response: Response,
    request_id: &Value,
) -> Result<crate::agent_gateway::code_mode::UpstreamReply, String> {
    use futures_util::StreamExt;
    let (parts, body) = response.into_parts();
    let status = parts.status.as_u16();
    let header = |name: &str| Some(parts.headers.get(name)?.to_str().ok()?.to_string());
    let session_id = header("mcp-session-id");
    let sse = header("content-type").is_some_and(|mime| mime.starts_with("text/event-stream"));
    let mut data: Vec<u8> = Vec::new();
    let mut event: Vec<u8> = Vec::new();
    let mut line_start = 0;
    let mut message = None;
    let mut chunks = body.into_data_stream();
    'read: while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|error| format!("Connector HTTP {status}: {error}"))?;
        let scanned = data.len();
        data.extend_from_slice(&chunk);
        if !sse {
            continue;
        }
        for at in scanned..data.len() {
            if data[at] != b'\n' {
                continue;
            }
            let line = &data[line_start..at];
            line_start = at + 1;
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if let Some(value) = line.strip_prefix(b"data:") {
                event.extend_from_slice(value);
                event.push(b'\n');
            } else if line.is_empty() {
                message = answer_to(&event, request_id);
                if message.is_some() {
                    break 'read;
                }
                event.clear();
            }
        }
    }
    if message.is_none() {
        message = answer_to(if sse { &event } else { &data }, request_id);
    }
    Ok(crate::agent_gateway::code_mode::UpstreamReply {
        status,
        session_id,
        message,
    })
}

/// The JSON-RPC response to `request_id` in a body, which may be a batch. An error without an
/// id answers whatever was asked.
fn answer_to(body: &[u8], request_id: &Value) -> Option<Value> {
    let parsed: Value = serde_json::from_slice(body).ok()?;
    let messages = match parsed {
        Value::Array(items) => items,
        single => vec![single],
    };
    messages.into_iter().find(|message| {
        (message.get("result").is_some() && message["id"] == *request_id)
            || (message.get("error").is_some()
                && (message["id"] == *request_id || message["id"].is_null()))
    })
}

async fn reserve_request() -> Result<tokio::sync::SemaphorePermit<'static>, StatusCode> {
    use tokio::sync::Semaphore;
    // ponytail: shared across connectors; split per origin if busy servers starve others.
    static WAITING: Semaphore = Semaphore::const_new(64);
    static ACTIVE: Semaphore = Semaphore::const_new(8);
    let queued = WAITING
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let active = tokio::time::timeout(Duration::from_secs(300), ACTIVE.acquire())
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    drop(queued);
    Ok(active)
}

async fn relay(
    client: Client,
    url: Url,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
    active: tokio::sync::SemaphorePermit<'static>,
    connector: Option<(&AppState, &str, &Authorize<'_>)>,
) -> Result<Response, StatusCode> {
    use futures_util::StreamExt;
    let mut request = client
        .request(method.clone(), url.clone())
        .header("accept", "application/json, text/event-stream");
    if method == Method::POST {
        let payload: Value = serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
        if payload["jsonrpc"] != "2.0"
            && !payload
                .as_array()
                .is_some_and(|a| !a.is_empty() && a.iter().all(|v| v["jsonrpc"] == "2.0"))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        request = request.json(&payload);
    }
    for key in ["mcp-session-id", "mcp-protocol-version"] {
        if let Some(value) = headers.get(key) {
            request = request.header(key, value);
        }
    }
    let send = |token: Option<&str>| {
        if let Some((_, _, authorize)) = connector {
            authorize()?;
        }
        let request = request
            .try_clone()
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok::<_, StatusCode>(if let Some(token) = token {
            request.bearer_auth(token)
        } else {
            request
        })
    };
    let token = if let Some((state, id, _)) = connector {
        oauth::access(state, id, &url, None).await?
    } else {
        None
    };
    let mut response = send(token.as_deref())?
        .send()
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if response.status() == StatusCode::UNAUTHORIZED {
        if let (Some((state, id, _)), Some(old)) = (connector, token) {
            let fresh = oauth::access(state, id, &url, Some(&old))
                .await?
                .ok_or(StatusCode::UNAUTHORIZED)?;
            response = send(Some(&fresh))?
                .send()
                .await
                .map_err(|_| StatusCode::BAD_GATEWAY)?;
            if response.status() == StatusCode::UNAUTHORIZED {
                oauth::rejected(state, id, &fresh).await?;
                return Err(StatusCode::UNAUTHORIZED);
            }
        }
    }
    if response.status().is_redirection() {
        return Err(StatusCode::BAD_GATEWAY);
    }
    let mut output = Response::builder()
        .status(response.status())
        .header("x-content-type-options", "nosniff")
        .header("cache-control", "no-store");
    if let Some(value) = response.headers().get("mcp-session-id") {
        output = output.header("mcp-session-id", value);
    }
    let mime = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(str::trim);
    if matches!(mime, Some("application/json" | "text/event-stream")) {
        output = output.header("content-type", mime.unwrap_or_default());
    // A 404 says the MCP session is gone, whatever its body is; the client opens a new one.
    } else if !matches!(response.status().as_u16(), 202 | 204 | 404) && method == Method::POST {
        return Err(StatusCode::BAD_GATEWAY);
    } else {
        return output
            .body(Body::empty())
            .map_err(|_| StatusCode::BAD_GATEWAY);
    }
    let mut remaining = 16 * 1024 * 1024usize;
    if response
        .content_length()
        .is_some_and(|size| size > remaining as u64)
    {
        return Err(StatusCode::BAD_GATEWAY);
    }
    let chunks = response.bytes_stream().map(move |chunk| {
        let _hold = &active;
        let bytes = chunk.map_err(std::io::Error::other)?;
        remaining = remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| std::io::Error::other("MCP response too large"))?;
        Ok::<_, std::io::Error>(bytes)
    });
    output
        .body(Body::from_stream(chunks))
        .map_err(|_| StatusCode::BAD_GATEWAY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_waits_for_long_tools_of_every_server() {
        let mut cmd = tokio::process::Command::new("codex");
        let connectors = [("docs".to_string(), "http://127.0.0.1:1/docs".to_string())];
        configure_codex(&mut cmd, "http://127.0.0.1:1/mcp", &connectors);
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy())
            .collect();
        for (name, path) in [("saint", "mcp"), ("docs", "docs")] {
            for wanted in [
                format!("mcp_servers.{name}.url=\"http://127.0.0.1:1/{path}\""),
                format!("mcp_servers.{name}.bearer_token_env_var=\"{CODEX_GATEWAY_TOKEN_ENV}\""),
                format!("mcp_servers.{name}.tool_timeout_sec=360"),
            ] {
                assert!(args.iter().any(|arg| *arg == wanted), "{wanted}: {args:?}");
            }
        }
    }

    #[tokio::test]
    async fn remote_auth_failure_preserves_rpc_ids() {
        let body = Bytes::from_static(
            br#"[{"method":"tools/list","id":3},{"method":"notifications/initialized"}]"#,
        );
        let response = reconnect(&body).unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let errors: Vec<Value> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0]["id"], 3);
        assert_eq!(errors[0]["error"]["code"], -32001);
    }

    #[test]
    fn management_requires_local_instance() {
        let mut state = AppState::with_db(None, None);
        let cfg = Arc::make_mut(&mut state.config);
        cfg.host = "127.0.0.1".into();
        cfg.client_scoped = false;
        cfg.public_url = None;
        assert!(available(&state));
        Arc::make_mut(&mut state.config).public_url = Some("https://example.org".into());
        assert!(!available(&state));
        let cfg = Arc::make_mut(&mut state.config);
        cfg.public_url = None;
        cfg.host = "0.0.0.0".into();
        assert!(!available(&state));
    }

    #[tokio::test]
    async fn each_desktop_on_a_host_has_its_own_connectors() {
        let root = std::env::temp_dir().join(format!("saint-host-{}", uuid::Uuid::new_v4()));
        let mut host = AppState::with_db(None, None);
        let config = Arc::make_mut(&mut host.config);
        config.host = "127.0.0.1".into();
        config.public_url = None;
        config.client_scoped = true;
        config.state_dir = root.clone();
        assert!(!available(&host));
        assert!(!available(&for_desktop(&host, Some("../escape"))));

        let laptop = for_desktop(&host, Some("laptop-0a1b2c3d"));
        let studio = for_desktop(&host, Some("studio-0a1b2c3d"));
        let url = Url::parse("https://example.org/mcp").unwrap();
        save(&laptop, Change::Connect(url, "Docs".into(), None))
            .await
            .unwrap();
        let ids = connector_ids(&laptop);
        assert_eq!(ids.len(), 1);
        assert!(connector_ids(&studio).is_empty());
        assert!(connector_ids(&host).is_empty());
        let found = oauth::find(&studio, "connectorId", &ids[0].1)
            .await
            .unwrap();
        assert!(found.is_null());

        let grant = |desktop: &AppState| crate::fast_tools_mcp::Grant {
            writable: true,
            connectors: endpoints(&laptop),
            code_mode_connectors: Vec::new(),
            desktop: desktop.connector_desktop.clone(),
            caller: None,
            provider: None,
        };
        let mut grants = host.fast_tools_grants.lock().unwrap();
        grants.insert("laptop".into(), grant(&laptop));
        grants.insert("unowned".into(), grant(&host));
        drop(grants);
        assert!(available(&for_token(&host, "laptop").unwrap()));
        assert!(!available(&for_token(&host, "unowned").unwrap()));
        assert!(!available(&for_token(&host, "unknown").unwrap()));

        // The browser runs on the desktop, so it comes back through that computer's tunnel.
        let back = |origin: &str| oauth::redirect(&laptop, &json!({ "redirectOrigin": origin }));
        assert_eq!(
            back("http://127.0.0.1:4555").unwrap(),
            "http://127.0.0.1:4555/oauth/mcp/callback"
        );
        for refused in [
            "",
            "https://127.0.0.1:4555",
            "http://127.0.0.1.example.org:4555",
            "http://192.168.1.4:3773",
        ] {
            assert!(back(refused).is_err(), "{refused}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn relay_only_sends_protocol_headers() {
        use axum::{routing::post, Json, Router};
        let app = Router::new().route(
            "/",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert!(!headers.contains_key("authorization"));
                assert!(!headers.contains_key("cookie"));
                assert_eq!(headers["mcp-session-id"], "test");
                (
                    [("set-cookie", "remote=1"), ("mcp-session-id", "next")],
                    Json(body),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer internal".parse().unwrap());
        headers.insert("cookie", "private=1".parse().unwrap());
        headers.insert("mcp-session-id", "test".parse().unwrap());
        let body = Bytes::from_static(br#"{"jsonrpc":"2.0","method":"tools/list","id":1}"#);
        let response = relay(
            Client::builder().no_proxy().build().unwrap(),
            url,
            Method::POST,
            headers,
            body.clone(),
            reserve_request().await.unwrap(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(response.headers()["mcp-session-id"], "next");
        assert!(!response.headers().contains_key("set-cookie"));
        let reply = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&reply).unwrap(),
            serde_json::from_slice::<Value>(&body).unwrap()
        );
        task.abort();
    }

    #[tokio::test]
    async fn relay_keeps_the_status_of_an_expired_session() {
        use axum::{routing::post, Router};
        let app = Router::new()
            .route(
                "/404",
                post(|| async { (StatusCode::NOT_FOUND, "Session expired") }),
            )
            .route(
                "/500",
                post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "Oops") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (route, expected) in [
            ("404", Ok(StatusCode::NOT_FOUND)),
            ("500", Err(StatusCode::BAD_GATEWAY)),
        ] {
            let result = relay(
                Client::builder().no_proxy().build().unwrap(),
                Url::parse(&format!("http://{address}/{route}")).unwrap(),
                Method::POST,
                HeaderMap::new(),
                Bytes::from_static(br#"{"jsonrpc":"2.0","method":"tools/list","id":1}"#),
                reserve_request().await.unwrap(),
                None,
            )
            .await;
            assert_eq!(result.map(|r| r.status()), expected);
        }
        task.abort();
    }

    #[tokio::test]
    async fn replies_are_read_from_json_and_open_event_streams() {
        use axum::response::IntoResponse;
        let id = json!("cm-1");
        let answer = json!({"jsonrpc":"2.0","id":"cm-1","result":{"ok":true}});
        let reply = read_reply(axum::Json(answer.clone()).into_response(), &id).await;
        assert_eq!(reply.unwrap().message, Some(answer.clone()));

        let events = [
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n".to_string(),
            "data: {\"jsonrpc\":\"2.0\",\"id\":\"other\",\"result\":{}}\r\n\r\n".to_string(),
            format!("event: message\r\ndata: {answer}\r\n\r"),
            "\n".to_string(),
        ];
        // The stream never ends by itself.
        let stream = futures_util::StreamExt::chain(
            futures_util::stream::iter(events.map(Ok::<_, std::io::Error>)),
            futures_util::stream::pending(),
        );
        let response = Response::builder()
            .header("content-type", "text/event-stream")
            .header("mcp-session-id", "s-1")
            .body(Body::from_stream(stream))
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), read_reply(response, &id))
            .await
            .expect("must stop at the answer")
            .unwrap();
        assert_eq!(reply.message, Some(answer));
        assert_eq!(reply.session_id.as_deref(), Some("s-1"));

        let empty = StatusCode::ACCEPTED.into_response();
        assert_eq!(read_reply(empty, &Value::Null).await.unwrap().message, None);
    }

    #[tokio::test]
    async fn probe_requires_an_initialize_result() {
        use axum::{routing::post, Router};
        let answer = json!({"jsonrpc":"2.0","id":0,"result":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "serverInfo":{"name":"fixture","version":"1"}}});
        let stream = format!(": hello\r\n\r\ndata: {answer}\r\n\r\n");
        let app = Router::new()
            .route(
                "/json",
                post(move |axum::Json(body): axum::Json<Value>| async move {
                    assert_eq!(body["method"], "initialize");
                    axum::Json(answer)
                }),
            )
            .route(
                "/stream",
                post(move || async move { ([("content-type", "text/event-stream")], stream) }),
            )
            .route(
                "/auth",
                post(|| async { axum::http::StatusCode::UNAUTHORIZED }),
            )
            .route(
                "/invalid",
                post(|| async { axum::Json(json!({"jsonrpc":"2.0","id":0,"result":{}})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::builder().no_proxy().build().unwrap();
        for (route, ok) in [
            ("json", true),
            ("stream", true),
            ("auth", false),
            ("invalid", false),
        ] {
            let url = Url::parse(&format!("http://{addr}/{route}")).unwrap();
            let outcome = initialize(client.clone(), &url).await;
            assert_eq!(matches!(outcome, Ok(None)), ok);
            assert_eq!(matches!(outcome, Ok(Some(_))), route == "auth");
        }
        server.abort();
    }

    #[test]
    fn rejects_non_public_targets_and_untrusted_names() {
        for ip in [
            "127.0.0.1",
            "169.254.169.254",
            "::1",
            "::ffff:127.0.0.1",
            "fd00::1",
            "10.1.2.3",
            "100.64.0.1",
        ] {
            assert!(!public(ip.parse().unwrap()));
        }
        for url in [
            "https://localhost",
            "https://user:pass@example.org",
            "http://example.org",
            "https://127.0.0.1",
        ] {
            assert!(target(&json!({"url":url})).is_err());
        }
        assert_eq!(
            server_name("Saint tool", &[]),
            "custom_saint_tool_connector"
        );
        for (id, name, url) in PRESETS {
            let pair = target(&json!({"presetId":id})).unwrap();
            assert_eq!(pair.0.as_str(), *url);
            assert_eq!(pair.1, *name);
            assert_eq!(pair, target(&json!({"url":url})).unwrap());
        }
    }

    #[test]
    fn reconnect_keeps_identity_and_disconnect_preserves_other_records() {
        let dir = std::env::temp_dir().join(format!("saint-connector-{}", uuid::Uuid::new_v4()));
        let path = dir.join("mcp-connectors.bin");
        let connect = |name: &str| {
            Change::Connect(
                Url::parse("https://mcp.example.org/").unwrap(),
                name.into(),
                None,
            )
        };
        let first = commit(&path, connect("Example")).unwrap();
        let id = first["connector"]["connectorId"]
            .as_str()
            .unwrap()
            .to_string();
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let other = json!({"connectorId":"other","authKind":"oauth","oauth":{"tokens":{"access_token":"private"}}});
        doc["connectors"]
            .as_array_mut()
            .unwrap()
            .push(other.clone());
        std::fs::write(&path, doc.to_string()).unwrap();
        let second = commit(&path, connect("Renamed")).unwrap();
        assert_eq!(second["connector"]["connectorId"], id);
        assert_eq!(second["connector"]["serverName"], "example_connector");
        assert_eq!(second["connector"]["name"], "Renamed");
        assert!(!second.to_string().contains("private"));
        for expected in [true, false] {
            assert_eq!(
                commit(&path, Change::Disconnect(id.clone())).unwrap()["disconnected"],
                expected
            );
        }
        let after: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(after["connectors"], json!([other]));
        std::fs::write(&path, b"malformed").unwrap();
        assert!(commit(&path, connect("Other")).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"malformed");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}

#[cfg(test)]
mod codex_shell_tests {
    #[test]
    fn the_gateway_token_is_excluded_and_user_excludes_are_kept() {
        let home = std::env::temp_dir().join(format!("saint-codex-home-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let args = |home: &std::path::Path| {
            let mut cmd = tokio::process::Command::new("codex");
            super::exclude_gateway_token_from_codex_shells(&mut cmd, home);
            cmd.as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            args(&home),
            [
                "-c",
                "shell_environment_policy.exclude=[\"SAINT_AGENT_GATEWAY_TOKEN\"]"
            ]
        );
        std::fs::write(
            home.join("config.toml"),
            "[shell_environment_policy]\nexclude = [\"AWS_*\"]\n",
        )
        .unwrap();
        assert_eq!(
            args(&home)[1],
            "shell_environment_policy.exclude=[\"AWS_*\",\"SAINT_AGENT_GATEWAY_TOKEN\"]"
        );
        let _ = std::fs::remove_dir_all(home);
    }
}
