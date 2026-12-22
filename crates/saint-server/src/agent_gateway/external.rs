//! The tools of `/mcp/external` (TypeScript `externalMcp/Layers/ExternalMcpGateway.ts`): what a
//! paired external MCP client may read and start in the projects it was granted.
//!
//! An integration has no thread or turn. Every tool checks its own scopes, and long ones check
//! again that the integration was not revoked meanwhile.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::automation_tools::{db_read, require_thread_shell};
use super::code_mode::{is_code_mode_tool, CodeMode};
use super::create_threads::CreationContext;
use super::creation_input::{decode_create_threads_input, stable_gateway_digest};
use super::external_input;
use super::{load_tools, GatewayError, GatewayTool, ToolFailure, ToolGroup};
use crate::external_mcp_bridge::VerifiedClient;
use crate::provider_instances::PROVIDER_KINDS;
use crate::AppState;

type ToolResult = Result<Value, ToolFailure>;

/// `EXTERNAL_MCP_DEFAULT_WAIT_MS`.
const DEFAULT_WAIT_MS: u64 = 30_000;
const MAX_RECENT_THREADS: usize = 5;

/// A verified integration, for one request.
pub(crate) struct ExternalClient {
    pub client: VerifiedClient,
    /// Threads created by snippets of this request, for its audit row.
    created_by_snippets: Mutex<Vec<String>>,
}

fn denied(code: &'static str, message: impl Into<String>) -> ToolFailure {
    GatewayError::new(code, message, None).into()
}

/// Computer tools are not served by this server (roadmap W2.6), so a task cannot be given them.
pub(super) fn computer_control_unavailable() -> ToolFailure {
    denied(
        "computer_control_unavailable",
        "Computer control is not available for tasks on this Saint server.",
    )
}

/// The terminal state a session alone shows (its turn may never have started).
fn session_end(shell: &Value) -> Option<&'static str> {
    match shell["session"]["status"].as_str() {
        Some("error") => Some("error"),
        Some("interrupted" | "stopped") => Some("interrupted"),
        _ => None,
    }
}

fn is_live(state: &str) -> bool {
    matches!(state, "pending" | "running")
}

fn is_terminal(state: &str) -> bool {
    matches!(state, "completed" | "error" | "interrupted")
}

fn latest_turn(shell: &Value) -> Option<(String, String)> {
    let latest = &shell["latestTurn"];
    let run = latest["turnId"].as_str()?;
    Some((
        run.to_string(),
        latest["state"].as_str().unwrap_or("pending").to_string(),
    ))
}

/// TypeScript `latestExternalMcpWaitState`: the run to follow once one shows up.
fn latest_wait_state(shell: &Value) -> Option<(Option<String>, String)> {
    let latest = latest_turn(shell);
    if let Some((run, state)) = latest.as_ref().filter(|(_, state)| is_live(state)) {
        return Some((Some(run.clone()), state.clone()));
    }
    if let Some(state) = session_end(shell) {
        return Some((None, state.to_string()));
    }
    latest.map(|(run, state)| (Some(run), state))
}

pub(crate) fn tools() -> &'static [GatewayTool] {
    static TOOLS: OnceLock<Vec<GatewayTool>> = OnceLock::new();
    TOOLS.get_or_init(|| load_tools(include_str!("external_tools.json"), ToolGroup::External))
}

impl ExternalClient {
    pub(crate) fn new(client: VerifiedClient) -> Self {
        Self {
            client,
            created_by_snippets: Mutex::default(),
        }
    }

    pub(super) fn integration_id(&self) -> &str {
        &self.client.integration_id
    }

    pub(super) fn has(&self, capability: &str) -> bool {
        self.client.capabilities.iter().any(|c| c == capability)
    }

    pub(super) fn permitted_tools(&self) -> Vec<&'static GatewayTool> {
        tools()
            .iter()
            .filter(|tool| self.has(&tool.required_capability))
            .collect()
    }

    /// TypeScript `assertActive`.
    pub(crate) fn assert_active(&self, state: &AppState) -> Result<(), ToolFailure> {
        let now = crate::rpc::features::now_iso();
        let active = db_read(state, |db| {
            db.external_mcp_integration_active(self.integration_id(), &now)
        })?;
        if active {
            return Ok(());
        }
        Err(denied(
            "external_credential_inactive",
            "The external MCP integration was revoked or expired.",
        ))
    }

    fn allows_project(&self, project_id: &str) -> bool {
        self.client
            .projects
            .iter()
            .any(|p| p.project_id == project_id)
    }

    /// TypeScript `assertProject`.
    pub(super) fn assert_project(&self, project_id: &str) -> Result<(), ToolFailure> {
        if self.allows_project(project_id) {
            return Ok(());
        }
        Err(denied(
            "project_denied",
            format!("This integration is not authorized for project \"{project_id}\"."),
        ))
    }

    /// TypeScript `assertTaskRead`: a task it created, or with `tasks:read-project` any task
    /// of an allowed project.
    fn assert_task_read(&self, state: &AppState, thread_id: &str) -> Result<(), ToolFailure> {
        if db_read(state, |db| {
            db.external_mcp_task_exists(self.integration_id(), thread_id)
        })? {
            return Ok(());
        }
        if self.has("tasks:read-project") {
            let shell = db_read(state, |db| db.get_thread_shell_json(thread_id))?;
            let Some(shell) = shell else {
                return Err(denied(
                    "task_not_found",
                    format!("Task \"{thread_id}\" was not found."),
                ));
            };
            if self.allows_project(shell["projectId"].as_str().unwrap_or_default()) {
                return Ok(());
            }
        }
        Err(denied(
            "task_denied",
            format!("This integration is not authorized to read task \"{thread_id}\"."),
        ))
    }

    /// TypeScript `resolveExternalMcpRuntimePolicy`: `(environment, runtime mode)`.
    pub(super) fn runtime_policy(
        &self,
        environment: Option<&str>,
        runtime_mode: Option<&str>,
    ) -> Result<(&'static str, &'static str), ToolFailure> {
        let environment = match environment {
            Some("local") => "local",
            _ => "worktree",
        };
        let runtime_mode = match runtime_mode {
            Some("full-access") => "full-access",
            Some("auto") => {
                return Err(denied(
                    "capability_denied",
                    "Auto execution is available only to Codex and Claude sessions.",
                ))
            }
            _ => "approval-required",
        };
        if environment == "local" && !self.has("runtime:local") {
            return Err(denied(
                "capability_denied",
                "Local-checkout execution requires the explicit \"runtime:local\" scope.",
            ));
        }
        if runtime_mode == "full-access" && !self.has("runtime:full-access") {
            return Err(denied(
                "capability_denied",
                "Full-access execution requires the explicit \"runtime:full-access\" scope.",
            ));
        }
        Ok((environment, runtime_mode))
    }

    /// `tools/list`.
    pub(crate) async fn definitions(self: &Arc<Self>, state: &Arc<AppState>) -> Vec<Value> {
        let mut out: Vec<Value> = self
            .permitted_tools()
            .iter()
            .map(|tool| tool.definition.clone())
            .collect();
        out.extend(CodeMode::external(state, self).definitions().await);
        out
    }

    /// The scope a tool needs, or `None` for an unknown tool.
    pub(crate) fn required_capability(name: &str) -> Option<&'static str> {
        if is_code_mode_tool(name) {
            return Some("projects:read");
        }
        tools()
            .iter()
            .find(|tool| tool.name() == name)
            .map(|tool| tool.required_capability.as_str())
    }

    /// Runs one tool whose scope was checked and returns its MCP result.
    pub(crate) async fn call(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        name: &str,
        args: Value,
    ) -> Value {
        if is_code_mode_tool(name) {
            return CodeMode::external(state, self).call(name, &args).await;
        }
        self.call_tool(state, name, &args).await
    }

    /// One tool other than Code Mode.
    async fn call_tool(self: &Arc<Self>, state: &Arc<AppState>, name: &str, args: &Value) -> Value {
        let result = match name {
            "saint_overview" => self.overview(state).await,
            "saint_capabilities" => self.capabilities(state, args).await,
            "saint_list_allowed_projects" => Ok(self.list_projects()),
            "saint_create_task" => self.create_task(state, args).await,
            "saint_wait_for_task" => self.wait_for_task(state, args).await,
            "saint_read_task" => self.read_task(state, args),
            "saint_send_message" => self.send_message(state, args).await,
            other => Err(format!("Unknown Saint tool \"{other}\".").into()),
        };
        match result {
            Ok(value) => super::tool_result_json(&value),
            Err(failure) => super::tool_result_failure(&failure),
        }
    }

    /// A call a snippet makes. It has the integration's scopes, checked anew.
    pub(super) async fn call_from_snippet(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        name: &str,
        args: &Value,
    ) -> Value {
        if let Err(failure) = self.assert_active(state) {
            return super::tool_result_failure(&failure);
        }
        let result = self.call_tool(state, name, args).await;
        if name == "saint_create_task" {
            if let Ok(mut created) = self.created_by_snippets.lock() {
                created.extend(created_thread_ids(&result));
            }
        }
        result
    }

    /// The threads this request created, for its audit row.
    pub(crate) fn created_task_ids(&self, name: &str, result: &Value) -> Vec<String> {
        if name == "saint_create_task" {
            return created_thread_ids(result);
        }
        let mut seen = std::collections::HashSet::new();
        let Ok(created) = self.created_by_snippets.lock() else {
            return Vec::new();
        };
        let ids = created.iter().filter(|id| seen.insert(*id));
        ids.cloned().collect()
    }

    fn integration_json(&self) -> Value {
        json!({
            "integrationId": self.client.integration_id,
            "name": self.client.name,
            "capabilities": self.client.capabilities,
        })
    }

    fn limits(&self) -> Value {
        json!({
            "oneTaskPerRequest": true,
            "maxPromptChars": external_input::MAX_PROMPT_CHARS,
            "maxWaitMs": external_input::MAX_WAIT_MS,
            "callsPerMinute": self.client.rate_limit_per_minute,
            "concurrentAgentTasks": self.client.concurrency_limit,
        })
    }

    fn list_projects(&self) -> Value {
        let projects: Vec<Value> = self
            .client
            .projects
            .iter()
            .map(|p| json!({ "projectId": p.project_id, "title": p.title }))
            .collect();
        json!({ "projects": projects })
    }

    async fn overview(&self, state: &Arc<AppState>) -> ToolResult {
        // Thread titles describe tasks the integration did not create, so they need the
        // explicit scope; counts alone are safe.
        let include_threads = self.has("tasks:read-project");
        let snapshot = super::thread_read_tools::snapshot(state)?;
        let mut by_project: HashMap<&str, Vec<&Value>> = HashMap::new();
        for thread in snapshot["threads"].as_array().into_iter().flatten() {
            if thread["archivedAt"].is_null() {
                let project = thread["projectId"].as_str().unwrap_or_default();
                by_project.entry(project).or_default().push(thread);
            }
        }
        let projects: Vec<Value> = self
            .client
            .projects
            .iter()
            .map(|project| {
                let mut threads = by_project
                    .remove(project.project_id.as_str())
                    .unwrap_or_default();
                let active = threads
                    .iter()
                    .filter(|t| t["latestTurn"]["state"] == "running")
                    .count();
                let mut out = json!({
                    "projectId": project.project_id,
                    "title": project.title,
                    "path": project.workspace_root,
                    "threads": { "total": threads.len(), "active": active },
                });
                if include_threads {
                    threads.sort_by(|a, b| b["updatedAt"].as_str().cmp(&a["updatedAt"].as_str()));
                    out["recentThreads"] = threads
                        .iter()
                        .take(MAX_RECENT_THREADS)
                        .map(|t| {
                            json!({
                                "threadId": t["id"],
                                "title": t["title"],
                                "state": t["latestTurn"]["state"].as_str().unwrap_or("idle"),
                                "updatedAt": t["updatedAt"],
                            })
                        })
                        .collect();
                }
                out
            })
            .collect();
        let availabilities = super::target::load_provider_availabilities(state).await;
        let providers: Vec<Value> = PROVIDER_KINDS
            .iter()
            .filter_map(|provider| availabilities.get(provider).map(|a| a.to_json(provider)))
            .collect();
        let mut integration = self.integration_json();
        integration["projectScope"] = json!(self.client.project_scope);
        let mut next_steps = vec![
            "Call saint_capabilities with a projectId to list the exact provider/model targets available to this integration.",
        ];
        for (capability, step) in [
            ("tasks:create", "Create work with saint_create_task."),
            (
                "tasks:wait",
                "Follow permitted work with saint_wait_for_task.",
            ),
            (
                "tasks:read",
                "Read permitted task results with saint_read_task.",
            ),
        ] {
            if self.has(capability) {
                next_steps.push(step);
            }
        }
        Ok(json!({
            "integration": integration,
            "projects": projects,
            "providers": providers,
            "defaults": { "environment": "worktree", "runtimeMode": "approval-required" },
            "limits": self.limits(),
            "nextSteps": next_steps,
        }))
    }

    async fn capabilities(&self, state: &Arc<AppState>, args: &Value) -> ToolResult {
        let project_id = args["projectId"].as_str().unwrap_or_default();
        if project_id.is_empty() {
            return Err("Missing required argument \"projectId\".".into());
        }
        self.assert_project(project_id)?;
        let project = super::visible_project(state, project_id)?
            .ok_or_else(|| ToolFailure::from(format!("Project \"{project_id}\" was not found.")))?;
        let catalogs =
            super::target::load_provider_catalogs(state, project["workspaceRoot"].as_str()).await;
        let mut construction = serde_json::Map::new();
        for catalog in &catalogs {
            let mut entry = json!({
                "modelValueSource": "providers[].models[].slug",
                "instanceIdValueSource": "providers[].instances[].instanceId",
                "instanceIdSelectionRule": "Use an enabled instanceId advertised for this provider; omit it to use the provider's default instance.",
            });
            let guidance = super::target::target_option_guidance(catalog);
            if let (Some(entry), Value::Object(guidance)) = (entry.as_object_mut(), guidance) {
                entry.extend(guidance);
            }
            construction.insert(catalog.provider.clone(), entry);
        }
        Ok(json!({
            "integration": self.integration_json(),
            "defaults": { "environment": "worktree", "runtimeMode": "approval-required" },
            "targetConstruction": construction,
            "providers": catalogs.iter().map(super::target::ProviderCatalog::to_json).collect::<Vec<_>>(),
            "limits": self.limits(),
        }))
    }

    async fn create_task(self: &Arc<Self>, state: &Arc<AppState>, args: &Value) -> ToolResult {
        let input = external_input::create_task(args)?;
        self.assert_project(input["projectId"].as_str().unwrap_or_default())?;
        self.runtime_policy(
            input["environment"].as_str(),
            input["runtimeMode"].as_str().filter(|mode| *mode != "auto"),
        )?;
        if input["enableComputerControl"] == true && !self.has("computer:control") {
            return Err(denied(
                "capability_denied",
                "Computer control requires the explicit \"computer:control\" scope.",
            ));
        }
        let mut target = json!({ "provider": input["provider"], "model": input["model"] });
        for key in ["instanceId", "options"] {
            if let Some(value) = input.get(key) {
                target[key] = value.clone();
            }
        }
        let mut spec = json!({
            "projectId": input["projectId"],
            "prompt": input["prompt"],
            "target": target,
        });
        for key in ["title", "environment", "runtimeMode", "baseRef"] {
            if let Some(value) = input.get(key) {
                spec[key] = value.clone();
            }
        }
        if input["enableComputerControl"] == true {
            spec["enableComputerControl"] = json!(true);
        }
        let plan = decode_create_threads_input(&json!({
            "requestId": input["requestId"],
            "threads": [spec],
        }))?;
        super::create_threads::run_detached(state, CreationContext::External(self.clone()), plan)
            .await
    }

    fn thread_detail(state: &AppState, thread_id: &str) -> ToolResult {
        db_read(state, |db| db.get_thread_json(thread_id))?
            .ok_or_else(|| format!("Thread \"{thread_id}\" was not found.").into())
    }

    fn read_task(&self, state: &AppState, args: &Value) -> ToolResult {
        let input = external_input::read_task(args)?;
        let thread_id = input["threadId"].as_str().unwrap_or_default();
        self.assert_task_read(state, thread_id)?;
        super::thread_read_tools::summarize_thread_detail(
            &Self::thread_detail(state, thread_id)?,
            &input,
        )
    }

    /// TypeScript `saint_wait_for_task` and `waitForExternalMcpTaskState`.
    async fn wait_for_task(&self, state: &Arc<AppState>, args: &Value) -> ToolResult {
        let input = external_input::wait_task(args)?;
        let thread_id = input["threadId"].as_str().unwrap_or_default();
        self.assert_task_read(state, thread_id)?;
        let shell = require_thread_shell(state, thread_id)?;
        let latest = latest_turn(&shell);
        let mut run_id = match input.get("runId") {
            Some(run) => run.as_str().map(ToString::to_string),
            None => latest.as_ref().map(|(run, _)| run.clone()),
        };
        // A session's state names no run, so it only counts while none is pinned or live.
        let live = latest.as_ref().is_some_and(|(_, state)| is_live(state));
        let ended = session_end(&shell).filter(|_| run_id.is_none() && !live);
        let mut current = match (ended, latest) {
            (Some(ended), _) => ended.to_string(),
            (None, Some((run, state))) if run_id.as_ref() == Some(&run) => state,
            _ => "pending".to_string(),
        };
        let timeout = input["timeoutMs"].as_u64().unwrap_or(DEFAULT_WAIT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout);
        let mut delay = 200u64;
        while !is_terminal(&current) && Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            tokio::time::sleep(
                Duration::from_millis(delay).min(left.max(Duration::from_millis(1))),
            )
            .await;
            self.assert_active(state)?;
            let shell = db_read(state, |db| db.get_thread_shell_json(thread_id))?;
            let Some(shell) = shell else {
                return Err(denied(
                    "thread_not_found",
                    format!("Thread \"{thread_id}\" was not found."),
                ));
            };
            if let Some(run) = &run_id {
                if let Some(now) = db_read(state, |db| db.projection_turn_state(thread_id, run))? {
                    current = now;
                }
            } else {
                (run_id, current) =
                    latest_wait_state(&shell).unwrap_or((None, "pending".to_string()));
            }
            delay = 1_000.min((delay * 3).div_ceil(2));
        }
        self.assert_active(state)?;
        let terminal = is_terminal(&current);
        let mut summary = (Value::Null, false);
        let mut failure = Value::Null;
        if terminal {
            let detail = Self::thread_detail(state, thread_id)?;
            let answer = detail["messages"].as_array().and_then(|messages| {
                messages
                    .iter()
                    .rev()
                    .find(|m| m["role"] == "assistant" && m["turnId"].as_str() == run_id.as_deref())
            });
            let text = answer
                .filter(|_| run_id.is_some())
                .and_then(|m| m["text"].as_str());
            summary = super::thread_read_tools::summarize_wait_text(text);
            if current == "error" {
                failure = json!(detail["session"]["lastError"]
                    .as_str()
                    .unwrap_or("Turn failed."));
            }
        }
        self.assert_active(state)?;
        Ok(json!({
            "threadId": thread_id,
            "runId": run_id,
            "state": current,
            "terminal": terminal,
            "timedOut": !terminal,
            "summary": summary.0,
            "summaryTruncated": summary.1,
            "error": failure,
            "readTask": { "tool": "saint_read_task", "arguments": { "threadId": thread_id } },
        }))
    }

    async fn send_message(&self, state: &Arc<AppState>, args: &Value) -> ToolResult {
        let max = external_input::MAX_PROMPT_CHARS;
        if args["message"]
            .as_str()
            .is_some_and(|text| text.encode_utf16().count() > max)
        {
            return Err(format!("Argument \"message\" must be at most {max} characters.").into());
        }
        let input = external_input::send_message(args)?;
        let thread_id = input["threadId"].as_str().unwrap_or_default();
        self.assert_task_read(state, thread_id)?;
        let target = require_thread_shell(state, thread_id)?;
        self.assert_project(target["projectId"].as_str().unwrap_or_default())?;

        let request_id = input["requestId"].as_str();
        let id = match request_id {
            Some(request_id) => stable_gateway_digest(
                &json!({
                    "integrationId": self.integration_id(),
                    "threadId": thread_id,
                    "requestId": request_id,
                }),
                32,
            ),
            None => uuid::Uuid::new_v4().to_string(),
        };
        let command_id = format!("external:{id}:send");
        let message_id = format!("external:{id}:message");
        let result = json!({ "threadId": thread_id, "messageId": message_id });
        // A retry gets the first message's id, even when both race.
        let accepted = || -> Result<bool, ToolFailure> {
            if request_id.is_none() {
                return Ok(false);
            }
            let receipt = db_read(state, |db| db.get_command_receipt(&command_id))?;
            Ok(receipt.is_some_and(|receipt| receipt.status == "accepted"))
        };
        if accepted()? {
            return Ok(result);
        }
        // Messages to a subagent steer the running child even in queue mode.
        if !target["archivedAt"].is_null() || !target["parentThreadId"].is_null() {
            return Err("Cannot message archived tasks or subagents.".into());
        }
        self.runtime_policy(
            Some(target["envMode"].as_str().unwrap_or("local")),
            target["runtimeMode"].as_str(),
        )?;
        self.assert_active(state)?;
        let command = json!({
            "type": "thread.turn.start",
            "commandId": command_id,
            "threadId": thread_id,
            "message": {
                "messageId": message_id,
                "role": "user",
                "text": input["message"],
                "attachments": [],
            },
            "dispatchMode": "queue",
            "dispatchOrigin": "agent",
            "runtimeMode": target["runtimeMode"],
            "interactionMode": target["interactionMode"],
            "createdAt": crate::rpc::features::now_iso(),
        });
        if let Err(failure) = super::thread_write_tools::dispatch(state, command).await {
            if !accepted()? {
                return Err(failure);
            }
        }
        Ok(result)
    }
}

/// TypeScript `createdThreadIds`.
fn created_thread_ids(result: &Value) -> Vec<String> {
    if result["isError"] == true {
        return Vec::new();
    }
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    let payload: Value = serde_json::from_str(text).unwrap_or_default();
    if let Some(id) = payload["threadId"].as_str() {
        return vec![id.to_string()];
    }
    let ids = payload["threadIds"].as_array().into_iter().flatten();
    ids.filter_map(|id| id.as_str().map(ToString::to_string))
        .collect()
}
