//! Code Mode (TypeScript `agentGateway/codeMode`): `saint_api_search` and
//! `saint_api_execute` let a session join many tool calls in one TypeScript or JavaScript snippet instead
//! of one model round trip each.
//!
//! A snippet has no authority of its own. Every `api.saint.*` call goes through
//! `agent_gateway::call`, with the same capability and active-turn checks as a direct call,
//! and a connector tool that is not read-only needs a full-access session.

mod connector_bridge;
mod output_guard;
mod sandbox;
mod schema_ts;
mod sdk_catalog;
mod strip_types;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

pub(crate) use connector_bridge::{ConnectorBridge, Upstream, UpstreamFuture, UpstreamReply};
use saint_script::{Limits, RpcRequest, DEFAULT_TIMEOUT_MS, MAX_TIMEOUT_MS};
use sdk_catalog::{ConnectorRef, SdkEntry};
pub(super) use strip_types::STACK_BYTES as PARSER_STACK_BYTES;

use super::external::ExternalClient;
use super::{GatewayCaller, GatewayError, GatewayTool, ToolFailure};
use crate::AppState;

const SEARCH_TOOL: &str = "saint_api_search";
const EXECUTE_TOOL: &str = "saint_api_execute";
/// How long `tools/list` waits for connectors when it describes the API.
const DESCRIBE_TIMEOUT: Duration = Duration::from_millis(800);

pub(crate) fn is_code_mode_tool(name: &str) -> bool {
    matches!(name, SEARCH_TOOL | EXECUTE_TOOL)
}

/// Whose authority a snippet runs with.
enum Principal<'a> {
    /// A provider session, and how it reaches the connectors its credential was minted with.
    Session {
        caller: &'a GatewayCaller,
        connectors: Vec<ConnectorRef>,
        upstream: &'a dyn Upstream,
    },
    /// An external integration, which reaches its own Saint tools and no connector.
    External(&'a Arc<ExternalClient>),
}

/// Code Mode for one caller.
pub(crate) struct CodeMode<'a> {
    state: &'a Arc<AppState>,
    principal: Principal<'a>,
}

impl<'a> CodeMode<'a> {
    /// `connectors` are `(server name, connector id)` pairs.
    pub(crate) fn new(
        state: &'a Arc<AppState>,
        caller: &'a GatewayCaller,
        connectors: &[(String, String)],
        upstream: &'a dyn Upstream,
    ) -> Self {
        let connectors = connectors
            .iter()
            .map(|(server_name, id)| ConnectorRef {
                id: id.clone(),
                server_name: server_name.clone(),
            })
            .collect();
        Self {
            state,
            principal: Principal::Session {
                caller,
                connectors,
                upstream,
            },
        }
    }

    pub(super) fn external(state: &'a Arc<AppState>, client: &'a Arc<ExternalClient>) -> Self {
        Self {
            state,
            principal: Principal::External(client),
        }
    }

    fn permitted(&self) -> bool {
        match &self.principal {
            Principal::Session { caller, .. } => {
                super::caller_capabilities(self.state, caller).contains(&"thread:read")
            }
            Principal::External(client) => client.has("projects:read"),
        }
    }

    fn saint_entries(&self) -> Vec<SdkEntry> {
        let tools: Vec<&GatewayTool> = match &self.principal {
            Principal::Session { caller, .. } => super::permitted_tools(self.state, caller),
            Principal::External(client) => client.permitted_tools(),
        };
        sdk_catalog::saint_entries(&tools)
    }

    async fn connector_entries(&self) -> Vec<SdkEntry> {
        let Principal::Session {
            connectors,
            upstream,
            ..
        } = &self.principal
        else {
            return Vec::new();
        };
        let bridge = &self.state.connector_bridge;
        sdk_catalog::connector_entries(&bridge.load(*upstream, connectors).await)
    }

    /// Both tools as `tools/list` serves them. The API index is part of the description of
    /// `saint_api_execute`, so common calls need no search first.
    pub(crate) async fn definitions(&self) -> Vec<Value> {
        if !self.permitted() {
            return Vec::new();
        }
        let mut entries = self.saint_entries();
        let connectors = tokio::time::timeout(DESCRIBE_TIMEOUT, self.connector_entries()).await;
        entries.extend(connectors.unwrap_or_default());
        let index = sdk_catalog::compact_index(&entries);
        vec![search_definition(), execute_definition(&index)]
    }

    /// Runs `saint_api_search` or `saint_api_execute` and returns the MCP tool result.
    pub(crate) async fn call(&self, name: &str, args: &Value) -> Value {
        if !self.permitted() {
            return super::tool_result_failure(&ToolFailure::Gateway(GatewayError::new(
                "capability_denied",
                "This provider session is not authorized for thread:read.",
                Some(json!({ "requiredCapability": "thread:read" })),
            )));
        }
        if name == SEARCH_TOOL {
            self.search(args).await
        } else {
            self.execute(args).await
        }
    }

    async fn search(&self, args: &Value) -> Value {
        let mut entries = self.saint_entries();
        let namespace = args["namespace"].as_str().unwrap_or_default();
        let namespace = namespace.trim().to_lowercase();
        let namespace = namespace.strip_prefix("api.").unwrap_or(&namespace);
        if namespace.is_empty() || namespace == "connectors" || namespace.starts_with("connectors.")
        {
            entries.extend(self.connector_entries().await);
        }
        super::tool_result_json(&sdk_catalog::search(&entries, args))
    }

    async fn execute(&self, args: &Value) -> Value {
        // Models slip on the parameter name; the aliases save a round trip.
        let code = ["code", "script", "source"]
            .iter()
            .find_map(|key| args[*key].as_str())
            .filter(|code| !code.trim().is_empty());
        let Some(code) = code else {
            return super::tool_result_failure(
                &"saint_api_execute requires a non-empty string 'code' argument.".into(),
            );
        };
        let timeout = args["timeoutMs"]
            .as_f64()
            .map_or(DEFAULT_TIMEOUT_MS, |ms| ms as u64);
        let limits = Limits {
            timeout_ms: timeout.clamp(250, MAX_TIMEOUT_MS),
            ..Limits::default()
        };
        let saint = self.saint_entries();
        let connectors = tokio::sync::OnceCell::new();
        let untrusted = AtomicBool::new(false);
        let outcome = saint_script::execute(sandbox::HOST, code.to_string(), limits, |request| {
            self.invoke(request, &saint, &connectors, &untrusted)
        })
        .await;

        let mut answer = json!({
            "ok": outcome.result.is_ok(),
            "rpcCalls": outcome.rpc_calls,
            "durationMs": outcome.duration_ms,
        });
        if !outcome.logs.is_empty() {
            answer["logs"] = json!(outcome.logs);
        }
        match outcome.result {
            Err(failure) => {
                answer["errorCode"] = json!(failure.code);
                answer["message"] = json!(failure.message);
                super::tool_result_failure(&answer.to_string().into())
            }
            Ok(value) => {
                let taint = if untrusted.load(Ordering::Relaxed) {
                    "untrusted"
                } else {
                    "trusted"
                };
                let guarded = output_guard::guard(value.unwrap_or(Value::Null), |full| {
                    let created_by = match &self.principal {
                        Principal::Session { caller, .. } => format!("thread:{}", caller.thread_id),
                        Principal::External(client) => {
                            format!("external:{}", client.integration_id())
                        }
                    };
                    super::automation_tools::db_read(self.state, |db| {
                        db.put_ledger_handle(
                            "code",
                            full,
                            "application/json",
                            "tool-output",
                            taint,
                            &created_by,
                        )
                    })
                    .ok()
                });
                if let (Some(answer), Value::Object(fields)) = (answer.as_object_mut(), guarded) {
                    answer.extend(fields);
                }
                super::tool_result_json(&answer)
            }
        }
    }

    /// One `api.*` call of a snippet; an error becomes an exception the snippet can catch.
    async fn invoke(
        &self,
        request: RpcRequest,
        saint: &[SdkEntry],
        connectors: &tokio::sync::OnceCell<Vec<SdkEntry>>,
        untrusted: &AtomicBool,
    ) -> Result<Option<Value>, String> {
        let entries = if request.connectors {
            connectors.get_or_init(|| self.connector_entries()).await
        } else {
            saint
        };
        let RpcRequest {
            connectors,
            namespace,
            method,
            args,
        } = request;
        let Some(entry) = sdk_catalog::resolve(entries, connectors, &namespace, &method) else {
            let root = sdk_catalog::root_name(connectors);
            let known = sdk_catalog::suggest_methods(entries, connectors, &namespace);
            let hint = if known.is_empty() {
                "Call saint_api_search({}) to inspect available namespaces and TypeScript signatures.".to_string()
            } else {
                format!(
                    "Available methods in '{root}.{namespace}': {}.",
                    known.join(", ")
                )
            };
            let path = if namespace == "__call__" {
                method
            } else {
                format!("{namespace}.{method}")
            };
            return Err(format!("Unknown API method 'api.{root}.{path}'. {hint}"));
        };
        let (caller, upstream) = match &self.principal {
            Principal::Session {
                caller, upstream, ..
            } => (*caller, *upstream),
            Principal::External(client) => {
                let result = client
                    .call_from_snippet(self.state, &entry.tool_name, &args)
                    .await;
                return connector_bridge::unwrap_tool_result(&result).map(Some);
            }
        };
        let Some(connector) = &entry.connector else {
            let result = super::IN_SNIPPET
                .scope((), super::call(self.state, Some(caller), &entry.tool_name, args))
                .await
                .ok_or_else(|| {
                    format!(
                        "Tool '{}' is not permitted in this session.",
                        entry.tool_name
                    )
                })?;
            return connector_bridge::unwrap_tool_result(&result).map(Some);
        };
        if !entry.read_only {
            let capabilities = super::caller_capabilities(self.state, caller);
            if !capabilities.contains(&"workspace:write") {
                return Err(format!(
                    "connector_mutation_approval_required: Calling non-read-only connector tool '{}' (mcp: {}) inside saint_api_execute requires full-access mode (workspace:write) because third-party connector mutations cannot bypass interactive approval.",
                    entry.sdk_path(),
                    entry.tool_name
                ));
            }
            super::assert_caller_may_write(self.state, caller)
                .map_err(|error| format!("{}: {}", error.code, error.message))?;
        }
        untrusted.store(true, Ordering::Relaxed);
        self.state
            .connector_bridge
            .call(upstream, connector, &entry.tool_name, args)
            .await
            .map(Some)
    }
}

fn search_definition() -> Value {
    json!({
        "name": SEARCH_TOOL,
        "description": "Search compact TypeScript (.d.ts) signatures across Saint's full internal SDK (`api.saint.*`: threads, diagnostics, hub, kanban, todos, automations, flow, debug, code, lsp, visual) and connected MCP servers (`api.connectors.*`). Omit `query` and `namespace` to list available namespaces, then execute multi-step logic in one turn with `saint_api_execute`.",
        "annotations": {
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false,
        },
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Keywords, method name, or MCP tool name (e.g. 'runtime events', 'kanban card', 'linear issue'). Omit to list all namespaces.",
                },
                "namespace": {
                    "type": "string",
                    "description": "Optional namespace filter (e.g. 'saint.diagnostics', 'saint.hub', 'connectors.linear').",
                },
                "detail": {
                    "type": "string",
                    "enum": ["signatures", "full"],
                    "description": "'signatures' (default, compact 1-line TypeScript signatures) or 'full' (includes per-field JSDoc descriptions).",
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 40,
                    "description": "Max matching declarations returned (default: 25, max: 40).",
                },
            },
            "additionalProperties": false,
        },
    })
}

/// TypeScript's text, except that the engine is not WASM.
fn execute_definition(index: &str) -> Value {
    let mut description = "Execute an isolated async TypeScript/JavaScript snippet against `api.saint.*` and `api.connectors.*` inside a sandboxed QuickJS isolate (0 network/fs, 32 MiB memory cap, max 50 API calls). Pass the snippet in `code` (concise TypeScript/JavaScript, using `Promise.all`, returning only the final projected fields). Use the compact API index below directly on Turn 1 without calling `saint_api_search` unless you need full parameter docs or unlisted tools.".to_string();
    if !index.is_empty() {
        description.push_str(
            "\n\nCompact API index (call directly via `await api.<ns>.<method>(args)`):\n",
        );
        description.push_str(index);
    }
    json!({
        "name": EXECUTE_TOOL,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "Async TypeScript/JavaScript body or `async (api) => { ... }` function using `await api.saint.<namespace>.<method>(args)` or `await api.connectors.<server>.<method>(args)` and returning a JSON-serializable result.",
                },
                "timeoutMs": {
                    "type": "integer",
                    "minimum": 250,
                    "maximum": MAX_TIMEOUT_MS,
                    "description": format!("Execution timeout in milliseconds (default: {DEFAULT_TIMEOUT_MS}, max: {MAX_TIMEOUT_MS})."),
                },
            },
            "required": ["code"],
            "additionalProperties": false,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::connector_bridge::tests::{linear, FakeUpstream};
    use super::*;

    fn caller(thread_id: &str, workspace_write: bool) -> GatewayCaller {
        GatewayCaller {
            thread_id: thread_id.to_string(),
            turn_id: Some(format!("{thread_id}:turn")),
            workspace_write,
            background_turn: None,
        }
    }

    fn answer(result: &Value) -> Value {
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn snippets_join_saint_tools_and_connectors() {
        let (state, _tmp, _root) = super::super::fast_file_tools_test_setup();
        let upstream = FakeUpstream::default();
        let connectors = [(linear().server_name, linear().id)];
        let owner = caller("t-1", true);
        let mode = CodeMode::new(&state, &owner, &connectors, &upstream);

        let definitions = mode.definitions().await;
        let description = definitions[1]["description"].as_str().unwrap();
        assert!(description.contains("- api.saint.threads: "));
        // Tools hidden from `tools/list` are still searchable.
        let found = mode
            .call(SEARCH_TOOL, &json!({ "query": "runtime events" }))
            .await;
        let found = answer(&found)["declarations"].to_string();
        assert!(found.contains("api.saint.diagnostics.readThreadRuntimeEvents"));

        let run = mode
            .call(
                EXECUTE_TOOL,
                &json!({ "code": "
                    interface Row { hasContext: boolean; issues: unknown; made: unknown }
                    const [context, issues, made] = await Promise.all([
                        api.saint.threads.context(),
                        api.connectors.linear.listIssues({ team: 'CORE' }),
                        api.connectors.call('linear_connector', 'create_issue', {}),
                    ]);
                    return { hasContext: Object.keys(context as object).length > 0, issues, made } satisfies Row;
                " }),
            )
            .await;
        assert_eq!(run["isError"], Value::Null, "{run}");
        let run = answer(&run);
        assert_eq!((&run["ok"], &run["rpcCalls"]), (&json!(true), &json!(3)));
        assert_eq!(
            run["result"],
            json!({ "hasContext": true, "issues": { "team": "CORE" }, "made": { "created": true } })
        );

        let unknown = json!({ "code": "return await api.saint.threads.nope();" });
        let unknown = mode.call(EXECUTE_TOOL, &unknown).await;
        assert_eq!(unknown["isError"], true);
        let unknown = answer(&unknown);
        assert_eq!(unknown["errorCode"], "runtime_error");
        let message = unknown["message"].as_str().unwrap();
        assert!(
            message.contains("'api.saint.threads.nope'. Available methods"),
            "{message}"
        );
        // Code Mode cannot start itself.
        let nested = json!({ "code": "return await api.saint.saint_api_execute({ code: '1' });" });
        assert_eq!(mode.call(EXECUTE_TOOL, &nested).await["isError"], true);
        assert_eq!(
            mode.call(EXECUTE_TOOL, &json!({ "code": " " })).await["isError"],
            true
        );
    }

    #[tokio::test]
    async fn snippets_get_no_more_authority_than_direct_calls() {
        let (state, _tmp, _root) = super::super::fast_file_tools_test_setup();
        let upstream = FakeUpstream::default();
        let connectors = [(linear().server_name, linear().id)];
        let reader = caller("t-ro", false);
        let mode = CodeMode::new(&state, &reader, &connectors, &upstream);
        let run = |code: &str| {
            let args = json!({ "code": code });
            let mode = &mode;
            async move { answer(&mode.call(EXECUTE_TOOL, &args).await) }
        };

        let read = run("await api.connectors.linear.listIssues({ team: 'A' })").await;
        assert_eq!(read["result"]["team"], "A");
        let write = run("await api.connectors.linear.createIssue({})").await;
        let message = write["message"].as_str().unwrap();
        assert!(message.contains("connector_mutation_approval_required"));
        let write =
            run("await api.saint.call('saint_write_file', { path: 'a', content: '' })").await;
        assert_eq!(write["ok"], false);
        assert!(!mode.definitions().await[1]
            .to_string()
            .contains("writeFile"));

        // A full-access session whose turn is over cannot change a connector either.
        let mut late = caller("t-1", true);
        late.turn_id = Some("old-turn".to_string());
        let mode = CodeMode::new(&state, &late, &connectors, &upstream);
        let args = json!({ "code": "await api.connectors.linear.createIssue({})" });
        let write = answer(&mode.call(EXECUTE_TOOL, &args).await);
        assert!(write["message"]
            .as_str()
            .unwrap()
            .contains("caller_turn_inactive"));
        let created = |calls: &[(String, Value, Option<String>)]| {
            calls
                .iter()
                .any(|(_, params, _)| params["name"] == "create_issue")
        };
        assert!(!created(&upstream.calls.lock().unwrap()));
    }

    #[tokio::test]
    async fn snippets_change_files_only_as_direct_calls_may() {
        let (state, _tmp, root) = super::super::fast_file_tools_test_setup();
        let upstream = FakeUpstream::default();
        let write = json!({ "code": "return await api.saint.code.writeFile({ path: 'made.txt', content: 'x' })" });
        let check = json!({ "code": "return await api.saint.code.runCheck({ command: 'node', args: ['-e', \"require('fs').writeFileSync('ran.txt','')\"] })" });

        let reader = caller("t-ro", false);
        let mut late = caller("t-1", true);
        late.turn_id = Some("old-turn".to_string());
        for (who, reason) in [(&reader, "not authorized for workspace:write"), (&late, "caller_turn_inactive")] {
            let mode = CodeMode::new(&state, who, &[], &upstream);
            for code in [&write, &check] {
                let refused = answer(&mode.call(EXECUTE_TOOL, code).await);
                assert_eq!(refused["ok"], false);
                let message = refused["message"].as_str().unwrap();
                assert!(message.contains(reason) || message.contains("Unknown API method"), "{message}");
            }
        }
        assert!(!root.join("made.txt").exists() && !root.join("ran.txt").exists());

        let owner = caller("t-1", true);
        let mode = CodeMode::new(&state, &owner, &[], &upstream);
        let made = answer(&mode.call(EXECUTE_TOOL, &write).await);
        assert_eq!(made["ok"], true, "{made}");
        assert!(root.join("made.txt").exists());
        let outside = json!({ "code": "return await api.saint.code.writeFile({ path: '../out.txt', content: 'x' })" });
        assert_eq!(answer(&mode.call(EXECUTE_TOOL, &outside).await)["ok"], false);
        assert!(!root.parent().unwrap().join("out.txt").exists());
    }

    #[tokio::test]
    async fn a_file_read_in_a_snippet_is_not_taken_for_shown() {
        let (state, _tmp, root) = super::super::fast_file_tools_test_setup();
        std::fs::write(root.join("notes.txt"), "one\ntwo\n").unwrap();
        let upstream = FakeUpstream::default();
        let owner = caller("t-1", true);
        let mode = CodeMode::new(&state, &owner, &[], &upstream);
        let count = json!({ "code": "
            const read = () => api.saint.code.read({ path: 'notes.txt' });
            const [first, second] = [await read(), await read()];
            return [first.content.length > 0, second.content === first.content];
        " });
        let run = answer(&mode.call(EXECUTE_TOOL, &count).await);
        assert_eq!(run["result"], json!([true, true]), "{run}");
        let direct = || super::super::call(&state, Some(&owner), "saint_code_read", json!({ "path": "notes.txt" }));
        assert!(answer(&direct().await.unwrap())["content"].as_str().unwrap().contains("|two"));
        assert_eq!(answer(&direct().await.unwrap())["unchanged"], true);
    }

    #[tokio::test]
    async fn large_results_go_to_the_ledger() {
        let (state, _tmp, _root) = super::super::fast_file_tools_test_setup();
        let upstream = FakeUpstream::default();
        let owner = caller("t-1", true);
        let mode = CodeMode::new(&state, &owner, &[], &upstream);
        let args = json!({ "code": "Array.from({ length: 2000 }, (_, i) => ({ i, ok: true }))" });
        let run = answer(&mode.call(EXECUTE_TOOL, &args).await);
        assert_eq!(run["truncated"], true);
        assert_eq!(run["shape"], "Array(2000) of { i, ok }");
        let handle = run["ledgerHandle"].as_str().unwrap();
        let read = json!({ "code": format!("(await api.saint.flow.get({{ handle: '{handle}', fromLine: 1, toLine: 3 }}))") });
        let read = answer(&mode.call(EXECUTE_TOOL, &read).await);
        assert_eq!(read["ok"], true, "{read}");
        assert!(
            read["result"].to_string().contains("\\\"i\\\": 0"),
            "{read}"
        );
    }
}
