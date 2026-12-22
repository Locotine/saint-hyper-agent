//! Lists and calls the tools of connected MCP servers for Code Mode (TypeScript
//! `mcpConnectors/codeModeBridge.ts`). Each connector keeps one upstream session and its tool
//! list for five minutes; a session the server forgot (404) is opened again once.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{json, Map, Value};

use super::sdk_catalog::{ConnectorRef, ConnectorTools};

const TOOLS_TTL: Duration = Duration::from_secs(5 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_TOOLS: usize = 500;
const MAX_LIST_PAGES: usize = 5;
const PROTOCOL_VERSION: &str = "2025-06-18";

/// One upstream answer: its HTTP status, session, and the JSON-RPC message, if any.
pub(crate) struct UpstreamReply {
    pub status: u16,
    pub session_id: Option<String>,
    pub message: Option<Value>,
}

pub(crate) type UpstreamFuture<'a> =
    Pin<Box<dyn Future<Output = Result<UpstreamReply, String>> + Send + 'a>>;

/// Sends JSON-RPC messages to a connector on behalf of one Saint session.
pub(crate) trait Upstream: Sync {
    fn send<'a>(
        &'a self,
        connector_id: &'a str,
        session_id: Option<String>,
        body: Value,
    ) -> UpstreamFuture<'a>;
}

#[derive(Default, Clone)]
struct Session {
    id: Option<String>,
    initialized: bool,
    tools: Option<(Instant, Vec<Value>)>,
}

#[derive(Default)]
pub(crate) struct ConnectorBridge {
    sessions: Mutex<HashMap<String, Session>>,
}

/// The `result` of a JSON-RPC answer, or why there is none.
fn rpc_result(reply: &UpstreamReply) -> Result<Value, String> {
    let Some(message) = reply.message.as_ref().filter(|m| m.is_object()) else {
        return Err(format!("Connector HTTP {}: Empty response.", reply.status));
    };
    if let Some(error) = message.get("error").filter(|e| e.is_object()) {
        return Err(error["message"]
            .as_str()
            .map_or_else(|| error.to_string(), str::to_string));
    }
    Ok(message
        .get("result")
        .filter(|r| r.is_object())
        .unwrap_or(message)
        .clone())
}

/// The fields Code Mode uses of the tools a server listed; entries without a name are dropped.
fn tool_definitions(raw: &Value) -> Vec<Value> {
    raw.as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| {
            let name = tool["name"].as_str().filter(|n| !n.trim().is_empty())?;
            let description = tool["description"]
                .as_str()
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .map_or_else(|| format!("MCP tool {name}"), str::to_string);
            let schema = Some(&tool["inputSchema"])
                .filter(|s| s.is_object())
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            let annotations: Map<String, Value> = ["readOnlyHint", "destructiveHint"]
                .into_iter()
                .filter_map(|key| {
                    let hint = tool["annotations"][key].as_bool()?;
                    Some((key.to_string(), json!(hint)))
                })
                .collect();
            Some(json!({
                "name": name,
                "description": description,
                "inputSchema": schema,
                "annotations": annotations,
            }))
        })
        .collect()
}

/// TypeScript `unwrapMcpCallPayload`: what a guest sees of an MCP tool result. An error
/// result becomes the message of the exception the guest can catch.
pub(super) fn unwrap_tool_result(payload: &Value) -> Result<Value, String> {
    let content = payload["content"].as_array().map_or(&[][..], Vec::as_slice);
    if payload["isError"] == true {
        let messages: Vec<String> = content
            .iter()
            .filter(|part| part.is_object())
            .map(|part| {
                part["text"]
                    .as_str()
                    .map_or_else(|| part.to_string(), str::to_string)
            })
            .filter(|line| !line.is_empty())
            .collect();
        return Err(if messages.is_empty() {
            "MCP tool returned an error.".to_string()
        } else {
            messages.join("\n")
        });
    }
    if let Some(structured) = payload.get("structuredContent") {
        return Ok(structured.clone());
    }
    let texts: Vec<&str> = content
        .iter()
        .filter(|part| part["type"] == "text")
        .map(|part| part["text"].as_str().unwrap_or_default())
        .collect();
    let Some(first) = texts.first().map(|text| text.trim()) else {
        return Ok(payload.clone());
    };
    if let Ok(parsed @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str(first) {
        return Ok(parsed);
    }
    if content.len() == 1 {
        return Ok(json!(first));
    }
    Ok(json!({ "text": texts.join("\n"), "content": content }))
}

impl ConnectorBridge {
    fn session(&self, connector_id: &str) -> Session {
        self.sessions
            .lock()
            .ok()
            .and_then(|sessions| sessions.get(connector_id).cloned())
            .unwrap_or_default()
    }

    fn update(&self, connector_id: &str, change: impl FnOnce(&mut Session)) {
        if let Ok(mut sessions) = self.sessions.lock() {
            change(sessions.entry(connector_id.to_string()).or_default());
        }
    }

    /// The upstream session id, after opening a session when there is none.
    async fn open(
        &self,
        upstream: &dyn Upstream,
        connector_id: &str,
        reset: bool,
    ) -> Result<Option<String>, String> {
        let known = self.session(connector_id);
        if known.initialized && !reset {
            return Ok(known.id);
        }
        let initialize = json!({
            "jsonrpc": "2.0",
            "id": format!("cm-init-{}", uuid::Uuid::new_v4()),
            "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "Saint", "version": env!("CARGO_PKG_VERSION") },
            },
        });
        let reply = upstream.send(connector_id, None, initialize).await?;
        rpc_result(&reply)?;
        let id = reply.session_id;
        self.update(connector_id, |session| {
            session.id.clone_from(&id);
            session.initialized = true;
        });
        let ready = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        // Servers may refuse the notification and still answer calls.
        let _ = upstream.send(connector_id, id.clone(), ready).await;
        Ok(id)
    }

    async fn request(
        &self,
        upstream: &dyn Upstream,
        connector_id: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let body = || {
            json!({
                "jsonrpc": "2.0",
                "id": format!("cm-{}", uuid::Uuid::new_v4()),
                "method": method,
                "params": params,
            })
        };
        let session = self.open(upstream, connector_id, false).await?;
        let had_session = session.is_some();
        let mut reply = upstream.send(connector_id, session, body()).await?;
        if reply.status == 404 && had_session {
            let session = self.open(upstream, connector_id, true).await?;
            reply = upstream.send(connector_id, session, body()).await?;
        }
        if let Some(id) = reply.session_id.take() {
            self.update(connector_id, |session| session.id = Some(id));
        }
        rpc_result(&reply)
    }

    async fn list_tools(
        &self,
        upstream: &dyn Upstream,
        connector: &ConnectorRef,
    ) -> Result<ConnectorTools, String> {
        let listed = |tools| ConnectorTools {
            connector: connector.clone(),
            tools,
        };
        if let Some((fetched, tools)) = self.session(&connector.id).tools {
            if fetched.elapsed() < TOOLS_TTL {
                return Ok(listed(tools));
            }
        }
        let mut tools = Vec::new();
        let mut params = json!({});
        for _ in 0..MAX_LIST_PAGES {
            let page = self
                .request(upstream, &connector.id, "tools/list", params)
                .await?;
            tools.extend(tool_definitions(&page["tools"]));
            tools.truncate(MAX_TOOLS);
            let next = page["nextCursor"].as_str().map(str::trim);
            match next.filter(|cursor| !cursor.is_empty()) {
                Some(cursor) if tools.len() < MAX_TOOLS => params = json!({ "cursor": cursor }),
                _ => break,
            }
        }
        self.update(&connector.id, |session| {
            session.tools = Some((Instant::now(), tools.clone()));
        });
        Ok(listed(tools))
    }

    /// The tools of every connector that answers; one that fails is left out.
    pub(super) async fn load(
        &self,
        upstream: &dyn Upstream,
        connectors: &[ConnectorRef],
    ) -> Vec<ConnectorTools> {
        let mut loaded = Vec::new();
        // Boxed so the stream does not borrow a closure with a higher-ranked lifetime.
        let probes: Vec<Pin<Box<dyn Future<Output = Option<ConnectorTools>> + Send + '_>>> =
            connectors
                .iter()
                .map(|connector| {
                    let probe = self.list_tools(upstream, connector);
                    Box::pin(
                        async move { tokio::time::timeout(PROBE_TIMEOUT, probe).await.ok()?.ok() },
                    ) as Pin<Box<dyn Future<Output = _> + Send + '_>>
                })
                .collect();
        let mut answers = futures_util::stream::iter(probes).buffered(4);
        while let Some(answer) = answers.next().await {
            loaded.extend(answer.filter(|server| !server.tools.is_empty()));
        }
        loaded
    }

    pub(super) async fn call(
        &self,
        upstream: &dyn Upstream,
        connector: &ConnectorRef,
        tool: &str,
        args: Value,
    ) -> Result<Value, String> {
        let params = json!({ "name": tool, "arguments": args });
        let call = self.request(upstream, &connector.id, "tools/call", params);
        let result = tokio::time::timeout(CALL_TIMEOUT, call)
            .await
            .map_err(|_| {
                format!(
                    "Connector '{}' timed out calling '{tool}' after {}ms.",
                    connector.server_name,
                    CALL_TIMEOUT.as_millis()
                )
            })??;
        unwrap_tool_result(&result)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A Linear-like server; `broken` answers every request with an HTTP error.
    #[derive(Default)]
    pub(in crate::agent_gateway::code_mode) struct FakeUpstream {
        pub calls: Mutex<Vec<(String, Value, Option<String>)>>,
        pub expired: Mutex<Option<String>>,
    }

    impl Upstream for FakeUpstream {
        fn send<'a>(
            &'a self,
            connector_id: &'a str,
            session_id: Option<String>,
            body: Value,
        ) -> UpstreamFuture<'a> {
            Box::pin(async move {
                let method = body["method"].as_str().unwrap().to_string();
                let opened = {
                    let mut calls = self.calls.lock().unwrap();
                    calls.push((method.clone(), body["params"].clone(), session_id.clone()));
                    calls.iter().filter(|c| c.0 == "initialize").count()
                };
                let reply = |status, message| {
                    Ok(UpstreamReply {
                        status,
                        session_id: None,
                        message,
                    })
                };
                if connector_id == "broken" {
                    return reply(500, None);
                }
                if session_id.is_some() && session_id == *self.expired.lock().unwrap() {
                    return reply(404, None);
                }
                let result = match method.as_str() {
                    "initialize" => {
                        return Ok(UpstreamReply {
                            status: 200,
                            session_id: Some(format!("s-{opened}")),
                            message: Some(json!({ "result": { "capabilities": {} } })),
                        })
                    }
                    "notifications/initialized" => return reply(202, None),
                    "tools/list" => json!({ "tools": [
                        { "name": "list_issues", "description": "List issues.", "annotations": { "readOnlyHint": true },
                          "inputSchema": { "type": "object", "properties": { "team": { "type": "string" } } } },
                        { "name": "create_issue", "annotations": { "destructiveHint": true } },
                        { "name": " " },
                    ] }),
                    _ if body["params"]["name"] == "list_issues" => json!({
                        "content": [{ "type": "text", "text": json!({ "team": body["params"]["arguments"]["team"] }).to_string() }],
                    }),
                    _ => json!({ "structuredContent": { "created": true } }),
                };
                reply(200, Some(json!({ "result": result })))
            })
        }
    }

    pub(in crate::agent_gateway::code_mode) fn linear() -> ConnectorRef {
        ConnectorRef {
            id: "linear".to_string(),
            server_name: "linear_connector".to_string(),
        }
    }

    #[tokio::test]
    async fn sessions_are_reused_and_reopened_and_broken_servers_skipped() {
        let bridge = ConnectorBridge::default();
        let upstream = FakeUpstream::default();
        let broken = ConnectorRef {
            id: "broken".to_string(),
            server_name: "broken_connector".to_string(),
        };
        let loaded = bridge.load(&upstream, &[broken, linear()]).await;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].tools.len(), 2);
        assert_eq!(loaded[0].tools[1]["description"], "MCP tool create_issue");
        let sent = upstream.calls.lock().unwrap().len();
        bridge.load(&upstream, &[linear()]).await;
        assert_eq!(
            upstream.calls.lock().unwrap().len(),
            sent,
            "tools are cached"
        );

        let opened = bridge.session("linear").id;
        upstream.expired.lock().unwrap().clone_from(&opened);
        let args = json!({ "team": "CORE" });
        let answer = bridge.call(&upstream, &linear(), "list_issues", args).await;
        assert_eq!(answer, Ok(json!({ "team": "CORE" })));
        assert_ne!(bridge.session("linear").id, opened);
    }

    #[test]
    fn tool_results_unwrap_like_typescript() {
        let text = |text: &str| json!({ "content": [{ "type": "text", "text": text }] });
        assert_eq!(
            unwrap_tool_result(&text(" {\"a\":1} ")),
            Ok(json!({ "a": 1 }))
        );
        assert_eq!(unwrap_tool_result(&text("42")), Ok(json!("42")));
        assert_eq!(
            unwrap_tool_result(&json!({ "x": 1 })),
            Ok(json!({ "x": 1 }))
        );
        let mut failed = text("Record not found");
        failed["isError"] = json!(true);
        assert_eq!(
            unwrap_tool_result(&failed),
            Err("Record not found".to_string())
        );
        let two = json!({ "content": [{ "type": "text", "text": "a" }, { "type": "image" }] });
        assert_eq!(unwrap_tool_result(&two).unwrap()["text"], "a");
    }
}
