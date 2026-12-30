//! `saint-server mcp gateway-proxy`: a stdio MCP server that forwards each newline-delimited
//! JSON-RPC message to the Saint gateway's HTTP endpoint (TypeScript `stdioProxyScript.ts`).
//!
//! ACP agents that do not advertise `mcpCapabilities.http` can only start stdio MCP servers,
//! so they get this proxy instead of the HTTP entry (TypeScript `buildAcpSaintMcpServers`).
//! The endpoint and the session's bearer token arrive in the proxy's own environment, never in
//! the agent's shell.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::task::AbortHandle;

pub const GATEWAY_URL_ENV: &str = "SAINT_AGENT_GATEWAY_URL";
pub const GATEWAY_TOKEN_ENV: &str = "SAINT_AGENT_GATEWAY_TOKEN";
const PROXY_SUBCOMMAND: [&str; 2] = ["mcp", "gateway-proxy"];

/// Whether the arguments ask for the proxy.
pub fn is_proxy_command(args: &[String]) -> bool {
    args.len() == PROXY_SUBCOMMAND.len() && args.iter().zip(PROXY_SUBCOMMAND).all(|(a, b)| a == b)
}

/// TypeScript `buildAcpSaintMcpServers`: the HTTP entry plus connectors when the agent
/// supports HTTP, otherwise this proxy over stdio (connectors need HTTP sessions the proxy does
/// not carry, so stdio agents run without them).
pub(crate) fn acp_saint_mcp_servers(
    url: &str,
    token: &str,
    connectors: &[(String, String)],
    supports_http: bool,
) -> Value {
    let name = crate::rpc::server_and_provider::mcp::SAINT_MCP_SERVER_NAME;
    let headers = json!([{ "name": "Authorization", "value": format!("Bearer {token}") }]);
    if supports_http {
        let mut servers =
            vec![json!({ "type": "http", "name": name, "url": url, "headers": headers })];
        servers.extend(connectors.iter().map(|(connector, endpoint)| {
            json!({ "type": "http", "name": connector, "url": endpoint, "headers": headers })
        }));
        return Value::Array(servers);
    }
    let Ok(exe) = std::env::current_exe() else {
        return json!([]);
    };
    json!([{
        "name": name,
        "command": exe.to_string_lossy(),
        "args": PROXY_SUBCOMMAND,
        "env": [
            { "name": GATEWAY_URL_ENV, "value": url },
            { "name": GATEWAY_TOKEN_ENV, "value": token },
        ],
    }])
}

fn request_key(message: &Value) -> Option<String> {
    let id = message.get("id")?;
    let method_ok = message.get("method").is_some_and(Value::is_string);
    (message["jsonrpc"] == "2.0" && method_ok && (id.is_string() || id.is_number()))
        .then(|| id.to_string())
}

fn cancelled_request_key(message: &Value) -> Option<String> {
    if message.get("id").is_some()
        || message["jsonrpc"] != "2.0"
        || message["method"] != "notifications/cancelled"
    {
        return None;
    }
    let id = message["params"].get("requestId")?;
    (id.is_string() || id.is_number()).then(|| id.to_string())
}

/// The answer to a message when no gateway is configured.
fn inactive_response(message: &Value) -> Vec<Value> {
    let Some(id) = message.get("id") else {
        return Vec::new();
    };
    let result = match message["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": message["params"]["protocolVersion"]
                .as_str()
                .filter(|v| !v.is_empty())
                .unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "saint", "version": "1.0.0" },
        }),
        Some("ping") => json!({}),
        Some("tools/list") => json!({ "tools": [] }),
        _ => {
            return vec![json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "Saint is not active for this session." },
            })]
        }
    };
    vec![json!({ "jsonrpc": "2.0", "id": id, "result": result })]
}

struct Gateway {
    client: reqwest::Client,
    url: String,
    token: String,
}

async fn forward(gateway: &Gateway, message: &Value) -> Vec<Value> {
    let id = message.get("id").cloned();
    let failed = |error: String| match &id {
        Some(id) => vec![json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32603, "message": format!("Saint gateway request failed: {error}") },
        })],
        None => Vec::new(),
    };
    let response = gateway
        .client
        .post(&gateway.url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("Authorization", format!("Bearer {}", gateway.token))
        .body(message.to_string())
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(error) => return failed(error.to_string()),
    };
    if response.status() == reqwest::StatusCode::ACCEPTED {
        return Vec::new();
    }
    match response.json::<Value>().await {
        Ok(Value::Array(items)) => items.into_iter().filter(Value::is_object).collect(),
        Ok(payload) if payload.is_object() => vec![payload],
        Ok(_) => Vec::new(),
        Err(error) => failed(error.to_string()),
    }
}

type Output = Arc<tokio::sync::Mutex<tokio::io::Stdout>>;

async fn write_message(output: &Output, message: &Value) {
    let mut stdout = output.lock().await;
    let _ = stdout.write_all(format!("{message}\n").as_bytes()).await;
    let _ = stdout.flush().await;
}

/// Running forwards by request id; the first owner of an id keeps its cancellation route.
type Active = Arc<Mutex<HashMap<String, AbortHandle>>>;

async fn handle_line(line: String, gateway: Option<Arc<Gateway>>, active: Active, output: Output) {
    let Ok(parsed) = serde_json::from_str::<Value>(&line) else {
        let error =
            json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}});
        return write_message(&output, &error).await;
    };
    let is_batch = parsed.is_array();
    let messages = match parsed {
        Value::Array(items) => items,
        single => vec![single],
    };
    if messages.is_empty() {
        let error =
            json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid Request"}});
        return write_message(&output, &error).await;
    }
    // Start every forward before applying cancellations, so a cancellation in the same batch
    // reaches its target whatever the order.
    let mut forwards = Vec::new();
    for message in &messages {
        let (message, gateway) = (message.clone(), gateway.clone());
        let key = request_key(&message);
        let handle = tokio::spawn(async move {
            match gateway {
                Some(gateway) => forward(&gateway, &message).await,
                None => inactive_response(&message),
            }
        });
        if let (Some(key), Ok(mut map)) = (key.clone(), active.lock()) {
            map.entry(key).or_insert_with(|| handle.abort_handle());
        }
        forwards.push((key, handle));
    }
    for message in &messages {
        if let Some(key) = cancelled_request_key(message) {
            if let Some(handle) = active.lock().ok().and_then(|map| map.get(&key).cloned()) {
                handle.abort();
            }
        }
    }
    let mut responses = Vec::new();
    for (key, handle) in forwards {
        let abort = handle.abort_handle();
        if let Ok(group) = handle.await {
            responses.extend(group);
        }
        if let (Some(key), Ok(mut map)) = (key, active.lock()) {
            if map.get(&key).is_some_and(|owner| owner.id() == abort.id()) {
                map.remove(&key);
            }
        }
    }
    match responses.len() {
        0 => {}
        _ if is_batch => write_message(&output, &Value::Array(responses)).await,
        _ => write_message(&output, &responses.swap_remove(0)).await,
    }
}

/// Runs the proxy until stdin closes. Returns the process exit status.
pub async fn run() -> i32 {
    let gateway = match (
        std::env::var(GATEWAY_URL_ENV)
            .ok()
            .filter(|v| !v.is_empty()),
        std::env::var(GATEWAY_TOKEN_ENV)
            .ok()
            .filter(|v| !v.is_empty()),
    ) {
        (Some(url), Some(token)) => Some(Arc::new(Gateway {
            // The gateway is on this computer; a proxy from the environment cannot reach it.
            client: reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("an HTTP client without a proxy"),
            url,
            token,
        })),
        _ => None,
    };
    let output: Output = Arc::new(tokio::sync::Mutex::new(tokio::io::stdout()));
    let active: Active = Arc::default();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut tasks = tokio::task::JoinSet::new();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        // Each line runs on its own, so a ping or a cancellation never waits behind a slow call.
        tasks.spawn(handle_line(
            line,
            gateway.clone(),
            active.clone(),
            output.clone(),
        ));
    }
    while tasks.join_next().await.is_some() {}
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acp_servers_pick_http_or_the_stdio_proxy() {
        let connectors = vec![("linear".to_string(), "http://127.0.0.1:1/c".to_string())];
        let http = acp_saint_mcp_servers("http://127.0.0.1:1/mcp", "tok", &connectors, true);
        assert_eq!(http.as_array().unwrap().len(), 2);
        assert_eq!(http[0]["type"], "http");
        assert_eq!(http[0]["name"], "saint");
        let stdio = acp_saint_mcp_servers("http://127.0.0.1:1/mcp", "tok", &connectors, false);
        assert_eq!(stdio.as_array().unwrap().len(), 1);
        assert_eq!(stdio[0]["args"], json!(["mcp", "gateway-proxy"]));
        assert_eq!(
            stdio[0]["env"][1],
            json!({"name": GATEWAY_TOKEN_ENV, "value": "tok"})
        );
        assert!(is_proxy_command(&["mcp".into(), "gateway-proxy".into()]));
        assert!(!is_proxy_command(&["mcp".into(), "serve".into()]));
    }

    #[test]
    fn messages_without_a_gateway_get_an_empty_server() {
        let init =
            inactive_response(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
        assert_eq!(init[0]["result"]["serverInfo"]["name"], "saint");
        let list = inactive_response(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
        assert_eq!(list[0]["result"]["tools"], json!([]));
        assert!(
            inactive_response(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                .is_empty()
        );
        assert_eq!(
            cancelled_request_key(
                &json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}})
            ),
            Some("3".into())
        );
    }

    #[tokio::test]
    async fn the_proxy_forwards_to_the_gateway() {
        let fixture = crate::rpc::features::tests::test_state();
        let state = fixture.0.clone();
        state.fast_tools_grants.lock().unwrap().insert(
            "proxy-tok".into(),
            crate::fast_tools_mcp::Grant {
                writable: false,
                connectors: Vec::new(),
                code_mode_connectors: Vec::new(),
                desktop: None,
                caller: None,
                provider: None,
            },
        );
        let app = axum::Router::new()
            .route(
                "/mcp",
                axum::routing::post(crate::fast_tools_mcp::post_mcp_fast_tools),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let gateway = Gateway {
            client: reqwest::Client::new(),
            url: format!("http://127.0.0.1:{port}/mcp"),
            token: "proxy-tok".into(),
        };
        let ping = forward(&gateway, &json!({"jsonrpc":"2.0","id":7,"method":"ping"})).await;
        assert_eq!(ping, vec![json!({"jsonrpc":"2.0","id":7,"result":{}})]);
        let note = forward(
            &gateway,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        assert!(note.is_empty());
        let bad = Gateway {
            token: "nope".into(),
            ..gateway
        };
        let denied = forward(&bad, &json!({"jsonrpc":"2.0","id":8,"method":"ping"})).await;
        assert_eq!(denied[0]["error"]["code"], -32600);
    }
}
