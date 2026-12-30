use super::{available, mcp_connector_list, pinned_client, save, AppState, Change, RpcError};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::{rngs::OsRng, RngCore};
use reqwest::{Client, Response, Url};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

const TTL: Duration = Duration::from_secs(600);
struct Pending {
    created: Instant,
    url: Url,
    name: String,
    existing: Value,
    verifier: String,
    auth: Value,
    redirect: String,
    /// Whose connector it becomes, on a host that serves several desktops.
    desktop: Option<Arc<str>>,
}
#[derive(Default)]
pub(crate) struct Runtime {
    refreshes: std::sync::Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    pending: std::sync::Mutex<HashMap<String, Pending>>,
    pub(super) updates: tokio::sync::Mutex<()>,
    #[cfg(test)]
    fixture: Option<String>,
}

/// Where the sign-in page sends the browser back. On a host the browser runs on the user's
/// computer, so the page returns to that computer's end of the tunnel (`redirectOrigin`), which
/// leads to this server.
pub(crate) fn redirect(state: &AppState, input: &Value) -> Result<String, RpcError> {
    if state.config.client_scoped {
        let origin = input["redirectOrigin"]
            .as_str()
            .and_then(|raw| Url::parse(raw).ok())
            .filter(|url| {
                url.scheme() == "http"
                    && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
                    && url.port().is_some()
            })
            .ok_or_else(|| {
                RpcError::new("Open Saint on the computer that connects to this host to sign in.")
            })?;
        return Ok(format!(
            "{}/oauth/mcp/callback",
            origin.origin().ascii_serialization()
        ));
    }
    let host = state.config.host.trim_matches(['[', ']']);
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    Ok(format!(
        "http://{host}:{}/oauth/mcp/callback",
        state.config.port
    ))
}
fn failed() -> RpcError {
    RpcError::new("Could not complete MCP sign-in.")
}
fn need_client() -> RpcError {
    RpcError::with_code(
        "Enter the OAuth app client ID and secret for this connector.",
        "mcp-connector-client-required",
    )
}
fn random() -> String {
    let mut bytes = [0; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub(super) async fn find(state: &AppState, key: &str, value: &str) -> Result<Value, RpcError> {
    let path = super::store_path(state).ok_or_else(failed)?;
    let bytes = match tokio::fs::read(path).await {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Value::Null),
        Err(_) => return Err(failed()),
    };
    if bytes.is_empty() {
        return Ok(Value::Null);
    }
    let public = mcp_connector_list(&bytes)?;
    let Some(item) = public
        .as_array()
        .and_then(|a| a.iter().find(|v| v[key] == value))
    else {
        return Ok(Value::Null);
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|_| failed())?;
    doc["connectors"]
        .as_array()
        .and_then(|a| {
            a.iter()
                .find(|v| v["connectorId"] == item["connectorId"] && v["url"] == item["url"])
        })
        .cloned()
        .ok_or_else(failed)
}

fn endpoint(_state: &AppState, raw: &str) -> Result<Url, RpcError> {
    let url = Url::parse(raw).map_err(|_| failed())?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(failed());
    }
    #[cfg(test)]
    if _state.mcp_oauth.fixture.as_deref() == Some(&url.origin().ascii_serialization()) {
        return Ok(url);
    }
    if url.scheme() != "https" || url.domain().is_none() {
        return Err(failed());
    }
    Ok(url)
}
async fn client(state: &AppState, url: &Url) -> Result<Client, RpcError> {
    #[cfg(test)]
    if state.mcp_oauth.fixture.as_deref() == Some(&url.origin().ascii_serialization()) {
        return Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| failed());
    }
    let _ = state;
    tokio::time::timeout(Duration::from_secs(10), pinned_client(url))
        .await
        .map_err(|_| failed())?
}
async fn read_json(mut response: Response) -> Result<Value, RpcError> {
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| failed())? {
        if data.len() + chunk.len() > 1024 * 1024 {
            return Err(failed());
        }
        data.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&data).map_err(|_| failed())
}
async fn discover(state: &AppState, urls: Vec<Url>) -> Result<Option<Value>, RpcError> {
    for url in urls {
        let result = client(state, &url)
            .await?
            .get(url)
            .timeout(Duration::from_secs(12))
            .send()
            .await
            .map_err(|_| failed())?;
        if matches!(result.status().as_u16(), 404 | 405) {
            continue;
        }
        if !result.status().is_success() {
            return Err(failed());
        }
        let doc = read_json(result).await?;
        if doc.is_object() {
            return Ok(Some(doc));
        }
        return Err(failed());
    }
    Ok(None)
}
fn parameter<'a>(challenge: &'a str, key: &str) -> Option<&'a str> {
    challenge.split_once(' ')?.1.split(',').find_map(|pair| {
        let (name, value) = pair.trim().split_once('=')?;
        name.eq_ignore_ascii_case(key)
            .then(|| value.trim().trim_matches('"'))
    })
}
async fn discovery(state: &AppState, url: &Url, challenge: &str) -> Result<Value, RpcError> {
    let origin = url.origin().ascii_serialization();
    let resource_urls = if let Some(raw) = parameter(challenge, "resource_metadata") {
        vec![endpoint(state, raw)?]
    } else {
        let base = format!("{origin}/.well-known/oauth-protected-resource");
        let mut urls = Vec::new();
        if url.path() != "/" {
            urls.push(endpoint(state, &format!("{base}{}", url.path()))?);
        }
        urls.push(endpoint(state, &base)?);
        urls
    };
    let resource = discover(state, resource_urls).await?.unwrap_or(Value::Null);
    if !resource.is_null() {
        let declared = endpoint(state, resource["resource"].as_str().ok_or_else(failed)?)?;
        let prefix = declared.path().trim_end_matches('/');
        if declared.origin() != url.origin()
            || !(url.path() == prefix || url.path().starts_with(&format!("{prefix}/")))
        {
            return Err(failed());
        }
    }
    let issuer = if resource.is_null() {
        origin.as_str()
    } else {
        resource["authorization_servers"][0]
            .as_str()
            .ok_or_else(failed)?
    };
    let server = endpoint(state, issuer)?;
    if server.query().is_some() {
        return Err(failed());
    }
    let base = server.origin().ascii_serialization();
    let path = server.path().trim_end_matches('/');
    let mut urls = vec![
        endpoint(
            state,
            &format!("{base}/.well-known/oauth-authorization-server{path}"),
        )?,
        endpoint(
            state,
            &format!("{base}/.well-known/openid-configuration{path}"),
        )?,
    ];
    if !path.is_empty() {
        urls.push(endpoint(
            state,
            &format!("{base}{path}/.well-known/openid-configuration"),
        )?);
    }
    let meta = discover(state, urls).await?.ok_or_else(failed)?;
    if endpoint(state, meta["issuer"].as_str().ok_or_else(failed)?)? != server
        || !meta["code_challenge_methods_supported"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "S256"))
    {
        return Err(failed());
    }
    for name in ["authorization_endpoint", "token_endpoint"] {
        endpoint(state, meta[name].as_str().ok_or_else(failed)?)?;
    }
    Ok(
        json!({"authorizationServerUrl":issuer,"authorizationServerMetadata":meta,"resourceMetadata":resource}),
    )
}

pub(super) async fn begin(
    state: &AppState,
    url: Url,
    name: String,
    input: &Value,
    challenge: &str,
    existing: Value,
) -> Result<Value, RpcError> {
    let redirect = redirect(state, input)?;
    let prior = &existing["oauth"];
    let supplied = input.get("clientId").is_some();
    if input.get("clientSecret").is_some() && !supplied {
        return Err(need_client());
    }
    let own = supplied || prior["userClient"] == true;
    if !own && url.as_str() == "https://mcp.slack.com/mcp" {
        return Err(need_client());
    }
    let discovery = discovery(state, &url, challenge).await?;
    let meta = &discovery["authorizationServerMetadata"];
    let info = if supplied {
        let id = input["clientId"]
            .as_str()
            .filter(|v| !v.trim().is_empty() && v.len() <= 256)
            .ok_or_else(need_client)?;
        let mut info = json!({"client_id":id});
        if let Some(secret) = input.get("clientSecret") {
            let secret = secret
                .as_str()
                .filter(|v| !v.is_empty() && v.len() <= 512)
                .ok_or_else(need_client)?;
            info["client_secret"] = json!(secret);
        }
        info
    } else if own {
        if prior["discovery"]["authorizationServerMetadata"]["token_endpoint"]
            != meta["token_endpoint"]
            || prior["discovery"]["authorizationServerMetadata"]["issuer"] != meta["issuer"]
        {
            return Err(need_client());
        }
        prior["clientInformation"].clone()
    } else {
        let registration = endpoint(
            state,
            meta["registration_endpoint"]
                .as_str()
                .ok_or_else(need_client)?,
        )?;
        let response=client(state,&registration).await?.post(registration).timeout(Duration::from_secs(15))
            .json(&json!({"client_name":"Saint","redirect_uris":[redirect],"grant_types":["authorization_code","refresh_token"],
                "response_types":["code"],"token_endpoint_auth_method":"none"}))
            .send().await.map_err(|_|failed())?;
        if !response.status().is_success() {
            return Err(need_client());
        }
        read_json(response).await?
    };
    let id = info["client_id"]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or_else(need_client)?;
    let resource = discovery["resourceMetadata"]["resource"]
        .as_str()
        .unwrap_or(url.as_str());
    let scope = parameter(challenge, "scope")
        .map(str::to_owned)
        .or_else(|| {
            discovery["resourceMetadata"]["scopes_supported"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
        });
    let verifier = random();
    let nonce = random();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut page = endpoint(
        state,
        meta["authorization_endpoint"].as_str().ok_or_else(failed)?,
    )?;
    if page.query_pairs().any(|(key, _)| {
        matches!(
            key.as_ref(),
            "state"
                | "client_id"
                | "redirect_uri"
                | "code_challenge"
                | "code_challenge_method"
                | "resource"
                | "response_type"
        )
    }) {
        return Err(failed());
    }
    page.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", id),
        ("redirect_uri", &redirect),
        ("state", &nonce),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("resource", resource),
    ]);
    if let Some(scope) = scope.filter(|v| !v.is_empty()) {
        page.query_pairs_mut().append_pair("scope", &scope);
    }
    // Validate the browser destination against the same public network policy.
    client(state, &page).await?;
    let auth = json!({"clientInformation":info,"discovery":discovery,"resource":resource,"userClient":own});
    let _guard = state.mcp_oauth.updates.lock().await;
    if find(state, "url", url.as_str()).await?["connectorId"] != existing["connectorId"] {
        return Err(RpcError::new("Connector changed during sign-in."));
    }
    let mut pending = state.mcp_oauth.pending.lock().map_err(|_| failed())?;
    let desktop = state.connector_desktop.clone();
    pending.retain(|_, p| p.created.elapsed() < TTL && (p.url != url || p.desktop != desktop));
    if pending.values().filter(|p| p.desktop == desktop).count() >= 30 {
        return Err(RpcError::new("Too many pending connector sign-ins."));
    }
    pending.insert(
        nonce.clone(),
        Pending {
            created: Instant::now(),
            url,
            name,
            existing: existing["connectorId"].clone(),
            verifier,
            auth,
            redirect,
            desktop,
        },
    );
    // Release the verifier and any client secret even when the browser never returns.
    let runtime = Arc::downgrade(&state.mcp_oauth);
    tokio::spawn(async move {
        tokio::time::sleep(TTL).await;
        if let Some(runtime) = runtime.upgrade() {
            if let Ok(mut pending) = runtime.pending.lock() {
                pending.remove(&nonce);
            }
        }
    });
    Ok(json!({"authorizationUrl":page.as_str(),"connector":null}))
}

async fn post<'a>(
    state: &AppState,
    auth: &'a Value,
    kind: &str,
    mut fields: Vec<(&'a str, &'a str)>,
) -> Result<Response, RpcError> {
    let metadata = &auth["discovery"]["authorizationServerMetadata"];
    let url = endpoint(state, metadata[kind].as_str().ok_or_else(failed)?)?;
    let info = &auth["clientInformation"];
    let id = info["client_id"].as_str().ok_or_else(failed)?;
    let mut req = client(state, &url)
        .await?
        .post(url)
        .timeout(Duration::from_secs(20));
    let secret = info["client_secret"].as_str();
    let methods = metadata[format!("{kind}_auth_methods_supported")].as_array();
    let registered = info["token_endpoint_auth_method"].as_str();
    let method = if kind == "revocation_endpoint" && methods.is_some() {
        None
    } else {
        registered
    }
    .unwrap_or_else(|| {
        if secret.is_none() {
            "none"
        } else if methods.is_some_and(|a| {
            !a.iter().any(|v| v == "client_secret_basic")
                && a.iter().any(|v| v == "client_secret_post")
        }) {
            "client_secret_post"
        } else {
            "client_secret_basic"
        }
    });
    match method {
        "none" => fields.push(("client_id", id)),
        "client_secret_post" => fields.extend([
            ("client_id", id),
            ("client_secret", secret.ok_or_else(need_client)?),
        ]),
        "client_secret_basic" => {
            // RFC 6749 section 2.3.1 encodes both components before the Basic separator.
            let encode =
                |value: &str| form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>();
            req = req.basic_auth(encode(id), Some(encode(secret.ok_or_else(need_client)?)));
        }
        _ => return Err(need_client()),
    }
    if kind == "token_endpoint" {
        if let Some(resource) = auth["resource"].as_str() {
            fields.push(("resource", resource));
        }
    }
    req.form(&fields).send().await.map_err(|_| failed())
}

async fn exchange(
    state: &AppState,
    auth: &Value,
    fields: Vec<(&str, &str)>,
) -> Result<Option<Value>, RpcError> {
    let response = post(state, auth, "token_endpoint", fields).await?;
    let status = response.status();
    let mut tokens = read_json(response).await?;
    if !status.is_success() {
        if matches!(
            tokens["error"].as_str(),
            Some("invalid_grant" | "invalid_client" | "unauthorized_client")
        ) {
            return Ok(None);
        }
        return Err(failed());
    }
    if !tokens["access_token"]
        .as_str()
        .is_some_and(|s| !s.is_empty())
        || !tokens["token_type"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("bearer"))
    {
        return Err(failed());
    }
    if tokens["refresh_token"].is_null() && auth["tokens"]["refresh_token"].is_string() {
        tokens["refresh_token"] = auth["tokens"]["refresh_token"].clone();
    }
    let mut next = auth.clone();
    let expires = tokens["expires_in"]
        .as_i64()
        .and_then(|v| v.checked_mul(1000))
        .and_then(|ms| chrono::Utc::now().timestamp_millis().checked_add(ms));
    next["expiresAtMs"] = json!(expires);
    next["tokens"] = tokens;
    Ok(Some(next))
}

async fn revoke(state: &AppState, auth: &Value) {
    if !auth["discovery"]["authorizationServerMetadata"]["revocation_endpoint"].is_string() {
        return;
    }
    for kind in ["refresh_token", "access_token"] {
        if let Some(token) = auth["tokens"][kind].as_str() {
            let result = post(
                state,
                auth,
                "revocation_endpoint",
                vec![("token", token), ("token_type_hint", kind)],
            )
            .await;
            if !result.is_ok_and(|r| r.status().is_success()) {
                tracing::warn!("MCP connector token revocation was not confirmed");
            }
        }
    }
}

pub(super) async fn disconnect(state: &AppState, id: &str) -> Result<Value, RpcError> {
    let guard = state.mcp_oauth.updates.lock().await;
    let old = find(state, "connectorId", id).await?;
    let result = save(state, Change::Disconnect(id.into())).await?;
    state
        .mcp_oauth
        .pending
        .lock()
        .map_err(|_| failed())?
        .retain(|_, p| p.existing != id);
    drop(guard);
    if result["disconnected"] == true && old["authKind"] == "oauth" {
        let app = state.clone();
        tokio::spawn(async move {
            revoke(&app, &old["oauth"]).await;
        });
    }
    Ok(result)
}

async fn finish(
    state: &AppState,
    pending: Pending,
    query: &HashMap<String, String>,
) -> Result<(), RpcError> {
    let meta = &pending.auth["discovery"]["authorizationServerMetadata"];
    if let Some(iss) = query.get("iss") {
        if meta["issuer"] != iss.as_str() {
            return Err(failed());
        }
    } else if meta["authorization_response_iss_parameter_supported"] == true {
        return Err(failed());
    }
    let code = query
        .get("code")
        .filter(|c| !c.is_empty())
        .ok_or_else(failed)?;
    let auth = exchange(
        state,
        &pending.auth,
        vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", &pending.verifier),
            ("redirect_uri", &pending.redirect),
        ],
    )
    .await?
    .ok_or_else(failed)?;
    let guard = state.mcp_oauth.updates.lock().await;
    let current = find(state, "url", pending.url.as_str()).await;
    let result = if current.is_ok_and(|item| item["connectorId"] == pending.existing) {
        save(
            state,
            Change::Connect(pending.url, pending.name, Some(auth.clone())),
        )
        .await
    } else {
        Err(failed())
    };
    drop(guard);
    if result.is_err() {
        revoke(state, &auth).await;
    }
    result.map(|_| ())
}

fn result_page(status: StatusCode, title: &str, message: &'static str) -> impl IntoResponse {
    let title = title
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;");
    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} · Saint</title>
<style>
:root {{ color-scheme: light dark; }}
body {{ margin: 0; min-height: 100vh; display: grid; place-items: center;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
  background: Canvas; color: CanvasText; }}
main {{ max-width: 420px; padding: 32px; text-align: center; overflow-wrap: anywhere; }}
h1 {{ font-size: 20px; font-weight: 600; margin: 0 0 8px; }}
p {{ margin: 0; opacity: 0.7; line-height: 1.5; }}
</style>
</head>
<body><main><h1>{title}</h1><p>{message}</p></main></body>
</html>"#
    );
    (
        status,
        [
            ("cache-control", "no-store"),
            ("referrer-policy", "no-referrer"),
            ("content-security-policy", "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'"),
        ],
        axum::response::Html(html),
    )
}

pub(crate) async fn callback(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    // Claim the attempt once, before any token exchange. Never reflect raw OAuth errors.
    let pending = query
        .get("state")
        .and_then(|key| state.mcp_oauth.pending.lock().ok()?.remove(key))
        .filter(|p| p.created.elapsed() < TTL)
        .map(|p| (super::for_desktop(&state, p.desktop.as_deref()), p))
        .filter(|(state, _)| available(state));
    let Some((state, pending)) = pending else {
        return result_page(
            StatusCode::BAD_REQUEST,
            "This sign-in link expired",
            "Start again from Saint under Settings → Connectors. You can close this tab.",
        );
    };
    let name = pending.name.clone();
    let message = if query.contains_key("error") || query.get("code").map_or(true, String::is_empty)
    {
        "Saint did not receive authorization. You can close this tab."
    } else if finish(&state, pending, &query).await.is_ok() {
        return result_page(
            StatusCode::OK,
            &format!("{name} is connected"),
            "You can close this tab and return to Saint.",
        );
    } else {
        "Saint could not complete the connection. Try again from Settings → Connectors. You can close this tab."
    };
    result_page(
        StatusCode::BAD_REQUEST,
        &format!("{name} was not connected"),
        message,
    )
}

// A second 401 for the previous token must reuse the rotated token. Other
// connectors and disconnects need not wait on this issuer's network requests.
pub(super) async fn access(
    state: &AppState,
    id: &str,
    url: &Url,
    rejected: Option<&str>,
) -> Result<Option<String>, StatusCode> {
    let lock = {
        let mut locks = state
            .mcp_oauth
            .refreshes
            .lock()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        locks.retain(|_, weak| weak.strong_count() > 0);
        let weak = locks.entry(id.to_owned()).or_default();
        let lock = weak.upgrade().unwrap_or_default();
        *weak = Arc::downgrade(&lock);
        lock
    };
    let _refresh = lock.lock().await;
    let item = find(state, "connectorId", id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if item["url"] != url.as_str() {
        return Err(StatusCode::NOT_FOUND);
    }
    if item["authKind"] == "none" {
        return Ok(None);
    }
    if item["status"] != "connected" {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let auth = &item["oauth"];
    let current = auth["tokens"]["access_token"]
        .as_str()
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let expiring = auth["expiresAtMs"]
        .as_i64()
        .is_some_and(|t| t <= chrono::Utc::now().timestamp_millis() + 60_000);
    if rejected.is_some_and(|s| s != current) || (rejected.is_none() && !expiring) {
        return Ok(Some(current.into()));
    }
    let next = if let Some(refresh) = auth["tokens"]["refresh_token"].as_str() {
        exchange(
            state,
            auth,
            vec![("grant_type", "refresh_token"), ("refresh_token", refresh)],
        )
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?
    } else if rejected.is_none()
        && auth["expiresAtMs"]
            .as_i64()
            .is_some_and(|t| t > chrono::Utc::now().timestamp_millis())
    {
        return Ok(Some(current.into()));
    } else {
        None
    };
    let token = next
        .as_ref()
        .and_then(|v| v["tokens"]["access_token"].as_str())
        .map(str::to_owned);
    let _guard = state.mcp_oauth.updates.lock().await;
    let latest = find(state, "connectorId", id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if latest["oauth"] != *auth || latest["status"] != "connected" || latest["url"] != item["url"] {
        drop(_guard);
        if latest.is_null() {
            if let Some(auth) = next {
                revoke(state, &auth).await;
            }
            return Err(StatusCode::NOT_FOUND);
        }
        return Err(StatusCode::UNAUTHORIZED);
    }
    save(state, Change::Tokens(id.into(), next))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    token.map(Some).ok_or(StatusCode::UNAUTHORIZED)
}
pub(super) async fn rejected(state: &AppState, id: &str, token: &str) -> Result<(), StatusCode> {
    let _guard = state.mcp_oauth.updates.lock().await;
    let item = find(state, "connectorId", id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if item["oauth"]["tokens"]["access_token"] == token {
        save(state, Change::Tokens(id.into(), None))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{relay, reserve_request};
    use super::*;
    use axum::{
        http::{HeaderMap, Method},
        routing::{get, post},
        Form, Json, Router,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };
    #[tokio::test]
    async fn own_client_refresh_after_restart_keeps_the_refresh_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let url = Url::parse("https://example.org/mcp").unwrap();
        let root = std::env::temp_dir().join(format!("saint-client-{}", uuid::Uuid::new_v4()));
        let open = || {
            let mut app = AppState::with_db(None, None);
            Arc::make_mut(&mut app.config).state_dir = root.clone();
            Arc::get_mut(&mut app.mcp_oauth).unwrap().fixture = Some(origin.clone());
            app
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let server = Router::new()
            .route(
                "/token",
                post(
                    |headers: HeaderMap, Form(form): Form<HashMap<String, String>>| async move {
                        let basic = base64::engine::general_purpose::STANDARD
                            .encode("id%3A%2B+one:key%2F%2B%3D%26");
                        assert_eq!(headers["authorization"], format!("Basic {basic}"));
                        assert!(!form.contains_key("client_secret"));
                        assert_eq!(form["refresh_token"], "retained");
                        Json(
                            json!({"token_type":"Bearer","access_token":"fresh","expires_in":3600}),
                        )
                    },
                ),
            )
            .route(
                "/revoke",
                post(
                    move |headers: HeaderMap, Form(form): Form<HashMap<String, String>>| {
                        let tx = tx.clone();
                        async move {
                            assert!(!headers.contains_key("authorization"));
                            assert_eq!(form["client_id"], "id:+ one");
                            assert_eq!(form["client_secret"], "key/+=&");
                            tx.send(form["token"].clone()).await.unwrap();
                            StatusCode::OK
                        }
                    },
                ),
            );
        let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let auth = json!({
            "clientInformation":{"client_id":"id:+ one","client_secret":"key/+=&","token_endpoint_auth_method":"client_secret_basic"},
            "discovery":{"authorizationServerUrl":origin,"authorizationServerMetadata":{
                "token_endpoint":format!("{origin}/token"),"revocation_endpoint":format!("{origin}/revoke"),
                "revocation_endpoint_auth_methods_supported":["client_secret_post"]}},
            "tokens":{"access_token":"old","refresh_token":"retained"},"userClient":true,
            "expiresAtMs":chrono::Utc::now().timestamp_millis()+30000
        });
        let first = super::super::save(
            &open(),
            Change::Connect(url.clone(), "Own app".into(), Some(auth)),
        )
        .await
        .unwrap();
        assert_eq!(first["connector"]["usesOwnOAuthApp"], true);
        let id = first["connector"]["connectorId"].as_str().unwrap();
        let app = open();
        assert_eq!(
            access(&app, id, &url, None).await.unwrap().as_deref(),
            Some("fresh")
        );
        let entry = find(&open(), "connectorId", id).await.unwrap();
        assert_eq!(entry["oauth"]["tokens"]["refresh_token"], "retained");
        assert_eq!(entry["updatedAt"], first["connector"]["updatedAt"]);
        disconnect(&app, id).await.unwrap();
        for token in ["retained", "fresh"] {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .unwrap()
                    .as_deref(),
                Some(token)
            );
        }
        task.abort();
        std::fs::remove_file(root.join("secrets/mcp-connectors.bin")).unwrap();
        std::fs::remove_dir(root.join("secrets")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[tokio::test]
    async fn oauth_roundtrip_and_rotation() {
        let mut app = AppState::with_db(None, None);
        let root = std::env::temp_dir().join(format!("saint-oauth-{}", uuid::Uuid::new_v4()));
        let cfg = Arc::make_mut(&mut app.config);
        cfg.state_dir = root.clone();
        cfg.host = "127.0.0.1".into();
        let local = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        cfg.port = local.local_addr().unwrap().port();
        cfg.upstream_url = None;
        cfg.public_url = None;
        cfg.client_scoped = false;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        Arc::get_mut(&mut app.mcp_oauth).unwrap().fixture = Some(origin.clone());
        let router = crate::build_router(app.clone());
        let local_task = tokio::spawn(async move { axum::serve(local, router).await.unwrap() });
        let callback_url = redirect(&app, &Value::Null).unwrap();
        let url = Url::parse(&format!("{origin}/mcp")).unwrap();
        let resource = json!({"resource":url.as_str(),"authorization_servers":[origin]});
        let metadata = json!({"issuer":origin,"token_endpoint":format!("{origin}/token"),
            "authorization_endpoint":format!("{origin}/authorize"),"registration_endpoint":format!("{origin}/register"),
            "revocation_endpoint":format!("{origin}/revoke"),"code_challenge_methods_supported":["S256"]});
        let challenge = Arc::new(Mutex::new(String::new()));
        let expected = challenge.clone();
        let refresh = Arc::new(AtomicUsize::new(0));
        let count = refresh.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let server=Router::new()
            .route("/.well-known/oauth-protected-resource/mcp",get(move||async move{Json(resource)}))
            .route("/.well-known/oauth-authorization-server",get(move||async move{Json(metadata)}))
            .route("/register",post(move|Json(body):Json<Value>|{
                let callback_url=callback_url.clone();
                async move{
                    assert_eq!(body["redirect_uris"][0],callback_url);
                    Json(json!({"client_id":"fixture"}))
                }
            }))
            .route("/token",post(move|Form(fields):Form<HashMap<String,String>>|{
                let expected=expected.clone();
                let count=count.clone();
                async move{
                    assert_eq!(fields["client_id"],"fixture");
                    assert!(fields["resource"].ends_with("/mcp"));
                    if fields["grant_type"]=="authorization_code"{
                        assert_eq!(fields["code"],"valid");
                        assert_eq!(URL_SAFE_NO_PAD.encode(Sha256::digest(fields["code_verifier"].as_bytes())),*expected.lock().unwrap());
                        return (StatusCode::OK,Json(json!({"access_token":"initial","refresh_token":"first","expires_in":3600,"token_type":"Bearer"})));
                    }
                    if count.fetch_add(1,Ordering::SeqCst)==0{
                        assert_eq!(fields["refresh_token"],"first");
                        (StatusCode::OK,Json(json!({"access_token":"new","refresh_token":"second","token_type":"bearer"})))
                    }else{
                        assert_eq!(fields["refresh_token"],"second");
                        (StatusCode::BAD_REQUEST,Json(json!({"error":"invalid_grant"})))
                    }
                }
            }))
            .route("/mcp",post(|headers:HeaderMap|async move{
                match headers["authorization"].to_str().unwrap(){
                    "Bearer initial"=>(StatusCode::UNAUTHORIZED,Json(json!({}))),
                    "Bearer new"=>(StatusCode::OK,Json(json!({"jsonrpc":"2.0","result":{"tools":[]}}))),
                    _=>panic!("unexpected authorization header"),
                }
            }))
            .route("/revoke",post(move|Form(fields):Form<HashMap<String,String>>|{
                let tx=tx.clone();async move{tx.send(fields["token"].clone()).await.unwrap();StatusCode::OK}
            }));
        let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let start = begin(
            &app,
            url.clone(),
            "Test & <script>".into(),
            &json!({}),
            "Bearer scope=\"read write\"",
            Value::Null,
        )
        .await
        .unwrap();
        let page = Url::parse(start["authorizationUrl"].as_str().unwrap()).unwrap();
        let fields: HashMap<_, _> = page.query_pairs().into_owned().collect();
        assert_eq!(fields["scope"], "read write");
        assert_eq!(fields["code_challenge_method"], "S256");
        *challenge.lock().unwrap() = fields["code_challenge"].clone();
        let browser = Client::builder().no_proxy().build().unwrap();
        let callback = |state: &str| {
            browser
                .get(&fields["redirect_uri"])
                .query(&[("state", state), ("code", "valid")])
                .send()
        };
        assert_eq!(
            callback("unknown").await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
        let response = callback(&fields["state"]).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html"));
        assert!(response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("default-src 'none'"));
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        let html = response.text().await.unwrap();
        assert!(html.contains("<h1>Test &amp; &lt;script&gt; is connected</h1>"));
        assert!(!html.contains("<script>"));
        assert!(!html.contains(&fields["state"]));
        let replay = callback(&fields["state"]).await.unwrap();
        assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
        assert!(replay
            .text()
            .await
            .unwrap()
            .contains("This sign-in link expired"));
        let path = root.join("secrets/mcp-connectors.bin");
        let public = mcp_connector_list(&std::fs::read(&path).unwrap()).unwrap();
        assert!(!public.to_string().contains("initial"));
        assert_eq!(public[0]["authKind"], "oauth");
        let id = public[0]["connectorId"].as_str().unwrap();
        app.fast_tools_grants.lock().unwrap().insert(
            "local".into(),
            crate::fast_tools_mcp::Grant {
                writable: true,
                caller: None,
                provider: None,
                code_mode_connectors: Vec::new(),
                desktop: None,
                connectors: vec![(
                    "test_connector".into(),
                    format!(
                        "http://127.0.0.1:{}/api/mcp/connectors/{id}",
                        app.config.port
                    ),
                )],
            },
        );
        let call = || async {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", "Bearer local".parse().unwrap());
            let authorize = || super::super::authorize_connector(&app, id, &headers);
            let response = relay(
                client(&app, &url).await.unwrap(),
                url.clone(),
                Method::POST,
                headers.clone(),
                axum::body::Bytes::from_static(
                    br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
                ),
                reserve_request().await.unwrap(),
                Some((&app, id, &authorize)),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        };
        tokio::join!(call(), call());
        assert_eq!(refresh.load(Ordering::SeqCst), 1);
        assert_eq!(
            access(&app, id, &url, Some("new")).await,
            Err(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(
            find(&app, "connectorId", id).await.unwrap()["status"],
            "needs-auth"
        );
        let existing = find(&app, "connectorId", id).await.unwrap();
        let denied = begin(
            &app,
            url.clone(),
            "Test".into(),
            &json!({"clientId":"mine"}),
            "",
            existing.clone(),
        )
        .await
        .unwrap();
        let page = Url::parse(denied["authorizationUrl"].as_str().unwrap()).unwrap();
        let nonce = page
            .query_pairs()
            .find(|(key, _)| key == "state")
            .unwrap()
            .1
            .into_owned();
        let response = browser
            .get(redirect(&app, &Value::Null).unwrap())
            .query(&[
                ("state", nonce.as_str()),
                ("error", "access_denied"),
                ("error_description", "private-details"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let html = response.text().await.unwrap();
        assert!(html.contains("Test was not connected"));
        assert!(!html.contains("private-details"));
        assert!(callback(&nonce)
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("This sign-in link expired"));
        let retry = begin(
            &app,
            url.clone(),
            "Test".into(),
            &json!({"clientId":"mine","clientSecret":"never-visible"}),
            "",
            existing,
        )
        .await
        .unwrap();
        assert!(!retry.to_string().contains("never-visible"));
        assert_eq!(disconnect(&app, id).await.unwrap()["disconnected"], true);
        assert!(app.mcp_oauth.pending.lock().unwrap().is_empty());
        for token in ["second", "new"] {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .unwrap()
                    .as_deref(),
                Some(token)
            );
        }
        assert!(find(&app, "connectorId", id).await.unwrap().is_null());
        task.abort();
        local_task.abort();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root.join("secrets")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
