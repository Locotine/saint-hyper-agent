//! Saint's agent gateway tools (TypeScript `apps/server/src/agentGateway`): the `saint_*` MCP
//! tools a provider session uses to act on Saint itself. They are served next to the Fast
//! Tools on the per-turn MCP endpoint and know which thread and turn is calling.
//!
//! Each tool keeps TypeScript's name, input schema, required capability and active-turn rule.

use serde_json::{json, Value};

use crate::AppState;

pub(crate) mod automation_tools;
mod completion_delivery;
#[cfg(test)]
mod context_budget;
mod context_pressure;
pub(crate) mod create_threads;
pub(crate) mod creation_input;
pub(crate) use creation_input::prompt_title_fallback;
mod delegated_attachments;
mod project_agent_input;
pub(crate) use completion_delivery::{claim_creator_context, spawn_completion_delivery};
pub(crate) use create_threads::recover_interrupted_operations as recover_interrupted_creations;
pub(crate) use diagnostic_tools::read_owner_page as read_owner_thread_diagnostics;
pub(crate) use check_log::is_error_line;
pub(crate) use hub_quota::HubQuota;
pub(crate) use hub_work::spawn_hub_work_queue;
pub(crate) use thread_read_tools::is_ordinary_project;
pub(crate) mod browser_tools;
pub(crate) mod computer_guidance;
mod computer_tools;
pub(crate) use computer_tools::{is_computer_tool, obvious_tab, ComputerMemory};
mod check_log;
pub(crate) mod claude_rules;
pub(crate) mod code_mode;
mod diagnostic_tools;
mod editor_tools;
mod external;
mod external_input;
#[cfg(test)]
mod external_tests;
mod fast_file_tools;
mod flow_tools;
mod hub_quota;
mod hub_work;
mod inline_visual_spec;
mod inline_visual_tools;
mod kanban_tools;
mod model_capabilities;
mod project_agent_tools;
mod sap_tools;
mod schema_sanitize;
pub(crate) mod shell_tool;
mod syntax_check;
mod target;
mod thread_read_tools;
pub(crate) mod thread_write_tools;
mod todo_tools;
mod tool_disclosure;
mod tool_input;

use automation_tools::require_thread_shell;
pub(crate) use external::ExternalClient;
pub(crate) use model_capabilities::{
    auto_effort_levels, claude_api_model_id, claude_auto_compact_window, codex_context_window,
    remember_claude_windows, remember_codex_windows,
};

/// The provider session calling a tool: its thread and the turn the credential was issued for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GatewayCaller {
    pub thread_id: String,
    pub turn_id: Option<String>,
    /// TypeScript `workspace:write`: leased only to a full-access session.
    pub workspace_write: bool,
    /// The turn that ended while background tasks of its provider still work. They keep the
    /// workspace files and the connectors, and nothing else a turn may do.
    pub background_turn: Option<String>,
}

tokio::task_local! {
    /// The remote desktop a running tool acts for (TypeScript `CurrentClientScope`).
    static CALLER_SCOPE: Option<String>;
    /// Set while a Code Mode snippet makes the call: its result goes to the snippet, and the
    /// model sees only what the snippet returns.
    static IN_SNIPPET: ();
}

/// The desktop the running tool acts for on a client-scoped server; `None` sees everything.
pub(super) fn caller_scope() -> Option<String> {
    CALLER_SCOPE.try_with(Clone::clone).ok().flatten()
}

/// TypeScript `callerClientScope`: on a client-scoped server, the owner of the caller thread's
/// project. A project from before scoping has no owner and stays unscoped.
fn scope_of_caller(state: &AppState, caller: &GatewayCaller) -> Option<String> {
    if !state.config.client_scoped {
        return None;
    }
    crate::client_access::ClientReadModel::load(state)
        .thread_owner(&caller.thread_id)
        .flatten()
        .map(ToString::to_string)
}

/// TypeScript `clientScopedSnapshotQuery`: a thread of another desktop does not exist for the
/// running tool.
pub(super) fn thread_visible(state: &AppState, thread_id: &str) -> bool {
    caller_scope().map_or(true, |scope| {
        crate::client_access::ClientReadModel::load(state).owns_thread(&scope, thread_id)
    })
}

/// The project row, when it exists for the running tool's desktop.
pub(super) fn visible_project(
    state: &AppState,
    project_id: &str,
) -> Result<Option<Value>, ToolFailure> {
    let scope = caller_scope();
    Ok(
        automation_tools::db_read(state, |db| db.get_project_json(project_id))?
            .filter(|p| scope.is_none() || p["ownerClientId"].as_str() == scope.as_deref()),
    )
}

/// A snapshot narrowed to the running tool's desktop.
pub(super) fn scoped_snapshot(snapshot: Value) -> Value {
    match caller_scope() {
        Some(scope) => crate::client_access::scope_snapshot_to_client(snapshot, &scope),
        None => snapshot,
    }
}

/// TypeScript `PROVIDER_SESSION_CAPABILITIES`: what every provider session may do.
const PROVIDER_SESSION_CAPABILITIES: &[&str] = &[
    "thread:read",
    "thread:write",
    "automation:write",
    "diagnostics:read",
    "browser:control",
    "device:control",
    "flow:write",
    "sap:send",
];

/// Which module handles a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolGroup {
    Automation,
    /// Its results can hold an image, so its module builds the whole MCP result.
    Browser,
    /// Only for a turn that asked for Computer. Builds the whole MCP result too.
    Computer,
    Create,
    HubWork,
    Diagnostics,
    Editor,
    /// Served only on `/mcp/external`, never to a provider session.
    External,
    FastFile,
    Flow,
    InlineVisual,
    Kanban,
    ProjectAgent,
    Sap,
    ThreadRead,
    ThreadWrite,
    Todo,
}

/// One gateway tool: its served definition and the rules checked before its handler runs.
pub(crate) struct GatewayTool {
    pub definition: Value,
    pub required_capability: String,
    pub requires_active_turn: bool,
    pub group: ToolGroup,
}

impl GatewayTool {
    pub(crate) fn name(&self) -> &str {
        self.definition["name"].as_str().unwrap_or_default()
    }
}

/// Reads TypeScript's tool definitions, which carry `requiredCapability` and
/// `requiresActiveTurn` next to what is served.
pub(crate) fn load_tools(definitions: &str, group: ToolGroup) -> Vec<GatewayTool> {
    let parsed: Vec<Value> = serde_json::from_str(definitions).unwrap_or_default();
    parsed
        .into_iter()
        .map(|mut definition| {
            let required_capability = definition["requiredCapability"]
                .as_str()
                .unwrap_or("thread:read")
                .to_string();
            let requires_active_turn = definition["requiresActiveTurn"] == true;
            if let Some(object) = definition.as_object_mut() {
                object.remove("requiredCapability");
                object.remove("requiresActiveTurn");
                // Served schemas are cleaned like TypeScript's `tools/list`.
                if let Some(schema) = object.get("inputSchema") {
                    let cleaned = schema_sanitize::sanitize_tool_input_schema(schema);
                    object.insert("inputSchema".to_string(), cleaned);
                }
            }
            GatewayTool {
                definition,
                required_capability,
                requires_active_turn,
                group,
            }
        })
        .collect()
}

/// What the caller's session may do: every provider session's capabilities, cut down to the
/// ceiling of the flow it works for (TypeScript `setCapabilityCeiling`). A flow step's thread
/// carries its run's ceiling, and so does every thread created from it at any depth.
pub(crate) fn caller_capabilities(state: &AppState, caller: &GatewayCaller) -> Vec<&'static str> {
    let mut thread_id = caller.thread_id.clone();
    let mut seen = std::collections::HashSet::new();
    let ceiling = loop {
        if !seen.insert(thread_id.clone()) {
            break None;
        }
        if let Ok(Some((run, _))) = crate::rpc::features::flow_node_for_thread(state, &thread_id) {
            break run["capabilityCeiling"].as_array().map(|caps| {
                caps.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            });
        }
        let source = state
            .db
            .as_ref()
            .and_then(|db| db.lock().ok()?.get_thread_shell_json(&thread_id).ok())
            .flatten()
            .and_then(|shell| shell["sourceThreadId"].as_str().map(ToString::to_string));
        match source {
            Some(source) => thread_id = source,
            None => break None,
        }
    };
    let leased = caller.workspace_write.then_some("workspace:write");
    let turn = caller.turn_id.as_deref();
    let computer = state.computer.is_on(&caller.thread_id, turn);
    let computer = computer.then_some("computer:control");
    PROVIDER_SESSION_CAPABILITIES
        .iter()
        .copied()
        .chain(leased)
        .chain(computer)
        .filter(|cap| {
            ceiling
                .as_ref()
                .map_or(true, |c| c.iter().any(|x| x == cap))
        })
        .collect()
}

/// A tool failure the model reads as `{ "error": { code, message, details } }`
/// (TypeScript `gatewayToolErrorResult`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GatewayError {
    pub code: &'static str,
    pub message: String,
    pub details: Option<Value>,
}

impl GatewayError {
    pub fn new(code: &'static str, message: impl Into<String>, details: Option<Value>) -> Self {
        Self {
            code,
            message: message.into(),
            details,
        }
    }
}

/// How a tool failed: a structured gateway error, or plain text (TypeScript keeps the plain
/// text form for ordinary input errors).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ToolFailure {
    Gateway(GatewayError),
    Text(String),
}

impl From<String> for ToolFailure {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<&str> for ToolFailure {
    fn from(text: &str) -> Self {
        Self::Text(text.to_string())
    }
}

impl From<GatewayError> for ToolFailure {
    fn from(error: GatewayError) -> Self {
        Self::Gateway(error)
    }
}

/// TypeScript `mcpToolResultJson`: compact JSON text.
pub(crate) fn tool_result_json(value: &Value) -> Value {
    json!({ "content": [{ "type": "text", "text": value.to_string() }] })
}

/// TypeScript `mcpToolResultError` and `gatewayToolErrorResult`.
pub(crate) fn tool_result_failure(failure: &ToolFailure) -> Value {
    match failure {
        ToolFailure::Text(text) => {
            json!({ "content": [{ "type": "text", "text": text }], "isError": true })
        }
        ToolFailure::Gateway(error) => {
            let mut body = json!({ "code": error.code, "message": error.message });
            if let Some(details) = &error.details {
                body["details"] = details.clone();
            }
            let mut result = tool_result_json(&json!({ "error": body }));
            result["isError"] = json!(true);
            result
        }
    }
}

fn tools() -> &'static [GatewayTool] {
    static TOOLS: std::sync::OnceLock<Vec<GatewayTool>> = std::sync::OnceLock::new();
    TOOLS.get_or_init(|| {
        // TypeScript `AgentGateway.ts` order: thread reads, diagnostics, then automations and flows.
        let mut tools = thread_read_tools::tools();
        tools.extend(diagnostic_tools::tools());
        // Thread creation and control come between diagnostics and automations.
        tools.extend(create_threads::tools());
        tools.extend(thread_write_tools::tools());
        tools.extend(automation_tools::tools());
        tools.extend(flow_tools::tools());
        tools.extend(sap_tools::tools());
        // TypeScript serves the browser and editor tools, the fast file tools, the kanban
        // tools, then the to-do tools.
        tools.extend(browser_tools::tools());
        tools.extend(computer_tools::tools());
        tools.extend(editor_tools::tools());
        tools.extend(fast_file_tools::tools());
        tools.extend(kanban_tools::tools());
        tools.extend(todo_tools::tools());
        tools.extend(inline_visual_tools::tools());
        // TypeScript serves the project agent tools and then the Hub tools last.
        tools.extend(project_agent_tools::tools());
        tools.extend(hub_work::tools());
        tools
    })
}

/// The gateway tools the caller's capabilities permit, in TypeScript order.
pub(crate) fn permitted_tools(
    state: &AppState,
    caller: &GatewayCaller,
) -> Vec<&'static GatewayTool> {
    let capabilities = caller_capabilities(state, caller);
    let browser = browser_tools::available(state, &caller.thread_id);
    tools()
        .iter()
        .filter(|tool| capabilities.contains(&tool.required_capability.as_str()))
        .filter(|tool| browser || tool.group != ToolGroup::Browser)
        .filter(|tool| tool.name() != shell_tool::NAME || shell_tool::offered(state, caller))
        .collect()
}

/// The gateway tools a caller sees in `tools/list`, in TypeScript order: the permitted tools
/// outside its hidden groups, then `saint_tools` and `saint_tool_call` when any are hidden.
pub(crate) fn definitions(state: &AppState, caller: Option<&GatewayCaller>) -> Vec<Value> {
    let Some(caller) = caller else {
        return Vec::new();
    };
    let permitted = permitted_tools(state, caller);
    let hidden = tool_disclosure::hidden_groups(state, caller);
    let mut listed: Vec<Value> = permitted
        .iter()
        .filter(|tool| {
            tool_disclosure::group_for(tool.name()).map_or(true, |g| !hidden.contains(g))
        })
        .map(|tool| tool.definition.clone())
        .collect();
    // Only a Claude turn can be ended from a tool, and not past the user's own `Stop` hooks.
    let claude = browser_tools::provider_of(state, caller).as_deref() == Some("claudeAgent");
    if !claude || claude_rules::of(state, &caller.thread_id).stop {
        for tool in listed.iter_mut().filter(|tool| tool["name"] == "saint_batch") {
            if let Some(input) = tool["inputSchema"]["properties"].as_object_mut() {
                input.remove("reply");
            }
        }
    }
    if !permitted.iter().any(|tool| tool.name() == shell_tool::NAME) {
        for tool in listed.iter_mut().filter(|tool| tool["name"] == "saint_batch") {
            let allowed = "/inputSchema/properties/calls/items/properties/tool/enum";
            if let Some(names) = tool.pointer_mut(allowed).and_then(Value::as_array_mut) {
                names.retain(|name| name != shell_tool::NAME);
            }
        }
    }
    if listed.len() < permitted.len() {
        listed.push(tool_disclosure::index_definition(
            permitted
                .iter()
                .any(|tool| tool.group == ToolGroup::Browser),
        ));
        listed.push(tool_disclosure::dispatch_definition());
    }
    listed
}

/// `saint_tools`: the hidden groups and their schemas for this caller.
pub(crate) fn describe_tools(
    state: &AppState,
    caller: Option<&GatewayCaller>,
    args: &Value,
) -> Value {
    let permitted = caller
        .map(|c| permitted_tools(state, c))
        .unwrap_or_default();
    tool_disclosure::describe_tools(args, &permitted)
}

pub(crate) use tool_disclosure::{
    unwrap_dispatch, SAINT_TOOLS_INDEX_TOOL, SAINT_TOOL_DISPATCH_TOOL,
};

/// TypeScript `assertCallerTurnActive`: a write is only accepted from the exact turn the
/// credential was issued for while that turn is still running.
pub(super) fn assert_caller_turn_active(
    state: &AppState,
    caller: &GatewayCaller,
) -> Result<(), GatewayError> {
    let Some(turn_id) = caller.turn_id.as_deref() else {
        return Err(GatewayError::new(
            "caller_turn_inactive",
            "This Saint write was rejected because this credential had no write authority for the exact active turn when the MCP request arrived.",
            Some(json!({ "callerThreadId": caller.thread_id, "latestTurnId": Value::Null })),
        ));
    };
    let shell = state
        .db
        .as_ref()
        .and_then(|db| {
            db.lock()
                .ok()?
                .get_thread_shell_json(&caller.thread_id)
                .ok()
        })
        .flatten();
    let Some(shell) = shell else {
        return Err(GatewayError::new(
            "caller_turn_inactive",
            "This Saint write was rejected because the caller thread could no longer be verified.",
            Some(json!({
                "callerThreadId": caller.thread_id,
                "error": format!("Thread \"{}\" was not found.", caller.thread_id),
            })),
        ));
    };
    let latest = &shell["latestTurn"];
    if latest["state"] != "running" || latest["turnId"] != turn_id {
        return Err(GatewayError::new(
            "caller_turn_inactive",
            "This Saint write was rejected because the turn that received this MCP request is no longer active. In-flight requests cannot inherit authority from a later turn.",
            Some(json!({
                "callerThreadId": caller.thread_id,
                "authorizedTurnId": turn_id,
                "latestTurnId": latest["turnId"],
                "latestTurnState": latest["state"],
            })),
        ));
    }
    Ok(())
}

/// Like [`assert_caller_turn_active`], for the workspace files and the connectors: the background
/// tasks of a turn that ended go on with them until the thread's next turn.
pub(super) fn assert_caller_may_write(
    state: &AppState,
    caller: &GatewayCaller,
) -> Result<(), GatewayError> {
    let latest = caller.background_turn.as_ref().and_then(|_| {
        let db = state.db.as_ref()?.lock().ok()?;
        let shell = db.get_thread_shell_json(&caller.thread_id).ok()??;
        shell["latestTurn"]["turnId"]
            .as_str()
            .map(ToString::to_string)
    });
    if latest.is_some() && latest == caller.background_turn {
        return Ok(());
    }
    assert_caller_turn_active(state, caller)
}

/// Runs a gateway tool for `caller` and returns the MCP tool result. Returns `None` when
/// `name` is not a gateway tool.
pub(crate) use context_pressure::context_pressure_hint;
#[cfg(test)]
pub(crate) use fast_file_tools::tests::setup as fast_file_tools_test_setup;

/// Whether a read names the caller's own thread the way models do: with no ID or a word for it.
/// A write must still name its thread exactly.
fn names_own_thread(tool: &GatewayTool, args: &Value) -> bool {
    let schema = &tool.definition["inputSchema"];
    let reads = tool.definition["annotations"]["readOnlyHint"] == true;
    let wanted = schema["required"].as_array().into_iter().flatten();
    if !reads || !wanted.into_iter().any(|name| name == "threadId") {
        return false;
    }
    match &args["threadId"] {
        Value::Null => true,
        Value::String(id) => {
            let id = id.trim().to_lowercase();
            matches!(id.as_str(), "" | "self" | "current" | "this" | "this thread")
        }
        _ => false,
    }
}

/// After a call that failed on its arguments: the tool's schema, which the model may never have
/// seen, since many clients list only some tools in full.
pub(crate) fn schema_hint(name: &str, result: &Value) -> Option<String> {
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    // Any other failure, such as a missing file or a refused access, is not about the schema.
    let about_arguments = ["Missing required argument", "Argument \"", "Invalid ", "Send exactly", "Pass exactly", "[invalid_input]", "Unsupported batch tool"];
    if result["isError"] != true || !about_arguments.iter().any(|start| text.starts_with(start)) {
        return None;
    }
    let tool = tools().iter().find(|tool| tool.name() == name)?;
    Some(format!("Input schema of {name}: {}", tool.definition["inputSchema"]))
}

pub(crate) async fn call(
    state: &std::sync::Arc<AppState>,
    caller: Option<&GatewayCaller>,
    name: &str,
    args: Value,
) -> Option<Value> {
    let tool = tools()
        .iter()
        .find(|tool| tool.definition["name"] == name)?;
    let Some(caller) = caller else {
        return Some(tool_result_failure(&ToolFailure::Gateway(GatewayError::new(
            "caller_session_inactive",
            "This Saint write was rejected because its provider-session authority is no longer active.",
            None,
        ))));
    };
    if tool.requires_active_turn {
        let may_run = if tool.required_capability == "workspace:write" {
            assert_caller_may_write(state, caller)
        } else {
            assert_caller_turn_active(state, caller)
        };
        if let Err(error) = may_run {
            return Some(tool_result_failure(&ToolFailure::Gateway(error)));
        }
    }
    if !caller_capabilities(state, caller).contains(&tool.required_capability.as_str()) {
        if tool.group == ToolGroup::Computer {
            state.computer.show_denial(state, caller, name);
        }
        return Some(tool_result_failure(&ToolFailure::Gateway(
            GatewayError::new(
                "capability_denied",
                format!(
                    "This provider session is not authorized for {}.",
                    tool.required_capability
                ),
                Some(json!({ "requiredCapability": tool.required_capability })),
            ),
        )));
    }
    let mut args = if args.is_object() { args } else { json!({}) };
    if names_own_thread(tool, &args) {
        args["threadId"] = json!(caller.thread_id);
    }
    let scope = scope_of_caller(state, caller);
    if tool.group == ToolGroup::Browser {
        let call = browser_tools::call(state, caller, name, &args);
        return Some(CALLER_SCOPE.scope(scope, call).await);
    }
    if tool.group == ToolGroup::Computer {
        let call = computer_tools::call(state, caller, name, &args);
        return Some(CALLER_SCOPE.scope(scope, call).await);
    }
    let outcome = CALLER_SCOPE
        .scope(scope, dispatch(state, caller, tool.group, name, &args))
        .await;
    if name == shell_tool::NAME {
        return Some(shell_tool::plain(outcome));
    }
    Some(match outcome {
        Ok(value) => tool_result_json(&value),
        Err(failure) => tool_result_failure(&failure),
    })
}

async fn dispatch(
    state: &std::sync::Arc<AppState>,
    caller: &GatewayCaller,
    group: ToolGroup,
    name: &str,
    args: &Value,
) -> Result<Value, ToolFailure> {
    match group {
        ToolGroup::Automation => automation_tools::call(state, caller, name, args).await,
        ToolGroup::Create => create_threads::call(state, caller, name, args).await,
        ToolGroup::HubWork => hub_work::call(state, caller, name, args).await,
        ToolGroup::Diagnostics => diagnostic_tools::call(state, caller, name, args).await,
        ToolGroup::Editor => editor_tools::call(state, caller, name, args).await,
        ToolGroup::Browser | ToolGroup::Computer | ToolGroup::External => {
            Err(format!("Unknown Saint tool \"{name}\".").into())
        }
        ToolGroup::FastFile => fast_file_tools::call(state, caller, name, args).await,
        ToolGroup::Flow => flow_tools::call(state, caller, name, args).await,
        ToolGroup::ThreadRead => thread_read_tools::call(state, caller, name, args).await,
        ToolGroup::ThreadWrite => thread_write_tools::call(state, caller, name, args).await,
        ToolGroup::InlineVisual => inline_visual_tools::call(state, caller, name, args).await,
        ToolGroup::Kanban => kanban_tools::call(state, caller, name, args).await,
        ToolGroup::ProjectAgent => project_agent_tools::call(state, caller, name, args).await,
        ToolGroup::Sap => sap_tools::call(state, caller, name, args).await,
        ToolGroup::Todo => todo_tools::call(state, caller, name, args).await,
    }
}
