//! Automation tools (TypeScript `agentGateway/automationTools.ts`): an agent creates, reads,
//! replaces and stops automations, and a run reports its result and keeps its memory.
//!
//! Definitions are TypeScript's, byte for byte (`automation_tools.json`). Writes go through the
//! same `automation.*` handlers the client uses, so their validation is shared.

use std::sync::Arc;

use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use super::tool_input::{read_bool, read_number, read_record, read_string, required_string};
use super::{GatewayCaller, GatewayTool, ToolFailure};
use crate::provider_instances::PROVIDER_KINDS;
use crate::rpc_ws::RpcOutcome;
use crate::AppState;

const DEFINITIONS: &str = include_str!("automation_tools.json");

const HEARTBEAT_DEFAULT_INTERVAL_MINUTES: f64 = 5.0;
const HEARTBEAT_DEFAULT_MAX_ITERATIONS: i64 = 50;
const VIEW_DEFAULT_RUNS: f64 = 5.0;
const VIEW_MAX_RUNS: f64 = 50.0;
/// TypeScript `DEFAULT_AUTOMATION_FAST_INTERVAL_MAX_ITERATIONS`.
const FAST_INTERVAL_MAX_ITERATIONS: i64 = 10;
/// TypeScript `DEFAULT_AUTOMATION_HEARTBEAT_COOLDOWN_SECONDS`.
const HEARTBEAT_COOLDOWN_SECONDS: i64 = 60;
/// TypeScript `DEFAULT_AUTOMATION_STOP_AFTER_CONSECUTIVE_FAILURES`.
const STOP_AFTER_CONSECUTIVE_FAILURES: i64 = 3;
/// TypeScript `DEFAULT_AUTOMATION_STOP_CONFIDENCE_THRESHOLD`.
const STOP_CONFIDENCE_THRESHOLD: f64 = 0.8;
/// TypeScript `AUTOMATION_MEMORY_MAX_BYTES`.
const MEMORY_MAX_BYTES: usize = 32 * 1024;
/// TypeScript `AUTOMATION_MEMORY_INJECTION_MAX_BYTES`.
const MEMORY_INJECTION_MAX_BYTES: usize = 8 * 1024;
const MEMORY_TRUNCATION_MARKER: &str = "[... older automation memory truncated ...]\n";
/// TypeScript `AUTOMATION_RUN_RESULT_SUMMARY_MAX_CHARS`.
const RESULT_SUMMARY_MAX_CHARS: usize = 2_000;

type ToolResult = Result<Value, ToolFailure>;

pub(super) fn tools() -> Vec<GatewayTool> {
    super::load_tools(DEFINITIONS, super::ToolGroup::Automation)
}

/// TypeScript `automationMemoryForEnvelope`: memory as a run sees it, the newest 8 KiB.
pub(crate) fn memory_for_envelope(content: &str) -> String {
    if content.len() <= MEMORY_INJECTION_MAX_BYTES {
        return if content.is_empty() {
            "(empty)".to_string()
        } else {
            content.to_string()
        };
    }
    let budget = MEMORY_INJECTION_MAX_BYTES - MEMORY_TRUNCATION_MARKER.len();
    let mut start = content.len() - budget;
    while !content.is_char_boundary(start) {
        start += 1;
    }
    format!("{MEMORY_TRUNCATION_MARKER}{}", &content[start..])
}

/// `undefined` (absent), `null`, or a positive integer (TypeScript `readNullablePositiveInteger`).
fn read_nullable_positive_integer(
    args: &Value,
    name: &str,
    required: bool,
) -> Result<Option<Option<i64>>, ToolFailure> {
    match args.get(name) {
        None => {
            if required {
                Err(format!("Missing required argument \"{name}\".").into())
            } else {
                Ok(None)
            }
        }
        Some(Value::Null) => Ok(Some(None)),
        Some(_) => {
            let value = read_number(args, name)?.unwrap_or_default();
            if value.fract() != 0.0 || value < 1.0 {
                return Err(
                    format!("Argument \"{name}\" must be a positive integer or null.").into(),
                );
            }
            Ok(Some(Some(value as i64)))
        }
    }
}

/// TypeScript `readModelSelectionArg`.
fn read_model_selection(args: &Value, name: &str) -> Result<Option<Value>, ToolFailure> {
    let Some(raw) = read_record(args, name)? else {
        return Ok(None);
    };
    let provider = required_string(raw, "provider")?;
    if !PROVIDER_KINDS.contains(&provider.as_str()) {
        return Err(format!(
            "Unknown provider \"{provider}\". Supported providers: {}.",
            PROVIDER_KINDS.join(", ")
        )
        .into());
    }
    let instance = read_string(raw, "instanceId", false)?;
    let model = required_string(raw, "model")?;
    let options = read_record(raw, "options")?.cloned();
    let mut selection = json!({ "provider": provider });
    if let Some(instance) = instance {
        selection["instanceId"] = json!(instance);
    }
    selection["model"] = json!(model);
    if let Some(options) = options {
        selection["options"] = options;
    }
    Ok(Some(selection))
}

fn read_mode(args: &Value) -> Result<String, ToolFailure> {
    // The default stays "heartbeat" for callers written before modes existed.
    let mode = read_string(args, "mode", false)?.unwrap_or_else(|| "heartbeat".into());
    if !matches!(mode.as_str(), "heartbeat" | "standalone" | "dedicated") {
        return Err(
            "Argument \"mode\" must be \"heartbeat\", \"standalone\", or \"dedicated\".".into(),
        );
    }
    Ok(mode)
}

fn read_notification_policy(args: &Value, required: bool) -> Result<Option<String>, ToolFailure> {
    let Some(policy) = read_string(args, "notificationPolicy", required)? else {
        return Ok(None);
    };
    if policy != "all" && policy != "failed-runs-only" {
        return Err(
            "Argument \"notificationPolicy\" must be \"all\" or \"failed-runs-only\".".into(),
        );
    }
    Ok(Some(policy))
}

fn read_worktree_mode(args: &Value) -> Result<Option<String>, ToolFailure> {
    let Some(mode) = read_string(args, "worktreeMode", false)? else {
        return Ok(None);
    };
    if !matches!(mode.as_str(), "auto" | "local" | "worktree") {
        return Err(
            "Argument \"worktreeMode\" must be \"auto\", \"local\", or \"worktree\".".into(),
        );
    }
    Ok(Some(mode))
}

fn read_memory_content(args: &Value) -> Result<String, ToolFailure> {
    // "content" is the legacy name of "memory".
    let value = if args["memory"].is_null() {
        &args["content"]
    } else {
        &args["memory"]
    };
    value
        .as_str()
        .map(ToString::to_string)
        .ok_or_else(|| "Argument \"memory\" must be a string.".into())
}

/// TypeScript `decodeSchedule`: agents may not create manual automations.
fn decode_schedule(
    state: &AppState,
    args: &Value,
) -> Result<Option<(Value, Option<f64>)>, ToolFailure> {
    let Some(raw) = read_record(args, "schedule")? else {
        return Ok(None);
    };
    if raw["type"] == "manual" {
        return Err("Agent schedules cannot use type \"manual\".".into());
    }
    if raw["type"] == "project-event" {
        return Err("Invalid automation schedule: project-event schedules are reserved for the Project Coordinator.".into());
    }
    let spacing =
        crate::rpc::features::automation_schedule_spacing_seconds(state, raw).map_err(|err| {
            ToolFailure::Text(format!("Invalid automation schedule: {}", err.message))
        })?;
    Ok(Some((raw.clone(), spacing)))
}

fn decode_completion_policy(args: &Value, required: bool) -> Result<Option<Value>, ToolFailure> {
    let Some(raw) = read_record(args, "completionPolicy")? else {
        if required {
            return Err("Missing required argument \"completionPolicy\".".into());
        }
        return Ok(None);
    };
    let kind = required_string(raw, "type")?;
    if kind == "none" {
        return Ok(Some(json!({ "type": "none" })));
    }
    if kind != "ai-evaluated" {
        return Err(
            "Argument \"completionPolicy.type\" must be \"none\" or \"ai-evaluated\".".into(),
        );
    }
    Ok(Some(json!({
        "type": kind,
        "stopWhen": required_string(raw, "stopWhen")?,
        "confidenceThreshold": read_number(raw, "confidenceThreshold")?.unwrap_or(STOP_CONFIDENCE_THRESHOLD),
    })))
}

// --- Shared lookups ---

pub(super) fn db_read<T>(
    state: &AppState,
    read: impl FnOnce(&saint_sqlite::SqliteStore) -> Result<T, saint_sqlite::SqliteStoreError>,
) -> Result<T, ToolFailure> {
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| ToolFailure::Text("DB unavailable".into()))?;
    let db = db
        .lock()
        .map_err(|_| ToolFailure::Text("Database lock poisoned".into()))?;
    read(&db).map_err(|err| ToolFailure::Text(err.to_string()))
}

/// TypeScript `requireThreadShell`.
pub(super) fn require_thread_shell(
    state: &AppState,
    thread_id: &str,
) -> Result<Value, ToolFailure> {
    db_read(state, |db| db.get_thread_shell_json(thread_id))?
        .filter(|_| super::thread_visible(state, thread_id))
        .ok_or_else(|| format!("Thread \"{thread_id}\" was not found.").into())
}

pub(super) fn privilege(runtime_mode: &str) -> u8 {
    match runtime_mode {
        "full-access" => 2,
        "auto" => 1,
        _ => 0,
    }
}

/// The caller's part in a hub (TypeScript `resolvePrincipalForThread`, coordinator and worker
/// kinds).
pub(super) enum HubRole {
    /// Runs the coordinator of this hub project.
    Coordinator(String),
    /// Works for this hub project.
    Worker(String),
    None,
}

/// TypeScript `ProjectAgentService.resolvePrincipalForThread`: a coordinator first, then a
/// managed worker or a task's assignee, then a thread a coordinator created whose tracking is
/// still pending.
pub(super) fn hub_role(state: &AppState, caller: &Value) -> Result<HubRole, ToolFailure> {
    let caller_id = caller["id"].as_str().unwrap_or_default();
    if let Some(hub) = db_read(state, |db| db.project_agent_coordinator_project(caller_id))? {
        return Ok(HubRole::Coordinator(hub));
    }
    let worker = db_read(state, |db| {
        db.project_agent_managed_worker_project(caller_id)
    })?
    .or(db_read(state, |db| {
        db.project_agent_task_project_for_thread(caller_id)
    })?)
    .or(
        match (
            caller["creationSource"].as_str(),
            caller["sourceThreadId"].as_str(),
        ) {
            (Some("saint_mcp"), Some(source)) => {
                db_read(state, |db| db.project_agent_coordinator_project(source))?
            }
            _ => None,
        },
    );
    Ok(worker.map_or(HubRole::None, HubRole::Worker))
}

/// TypeScript `assertCallerMayDriveThread`: a caller may not drive a thread that runs with more
/// privileges than its own, a worktree-isolated caller may not drive the shared checkout, and
/// hub workers and coordinators stay inside their hub.
pub(super) fn assert_caller_may_drive_thread(
    state: &AppState,
    caller: &Value,
    target: &Value,
) -> Result<(), ToolFailure> {
    let target_id = target["id"].as_str().unwrap_or_default();
    let caller_mode = caller["runtimeMode"]
        .as_str()
        .unwrap_or("approval-required");
    let target_mode = target["runtimeMode"]
        .as_str()
        .unwrap_or("approval-required");
    if privilege(target_mode) > privilege(caller_mode) {
        return Err(format!("Thread \"{target_id}\" runs in \"{target_mode}\" mode but your thread runs in \"{caller_mode}\"; you cannot drive higher-privileged threads. Ask the user to do this or to elevate your thread.").into());
    }
    if caller["envMode"] == "worktree" && target["envMode"].as_str().unwrap_or("local") == "local" {
        return Err(format!("Thread \"{target_id}\" runs on the shared local checkout but your thread is isolated in a worktree; you cannot drive local-checkout threads. Ask the user to do this from a local thread.").into());
    }
    // TypeScript `ProjectAgentService.assertCallerMayDriveManagedThread`.
    let coordinator = match hub_role(state, caller)? {
        HubRole::Worker(_) => {
            return Err("Workers cannot create further workers by default.".into())
        }
        HubRole::Coordinator(hub) => Some(hub),
        HubRole::None => None,
    };
    let Some(hub) = coordinator else {
        return Ok(());
    };
    let target_project = target["projectId"].as_str().unwrap_or_default();
    if target_project == hub {
        return Ok(());
    }
    let blocked = || ToolFailure::Text("Cross-project control is blocked.".into());
    let linked = db_read(state, |db| db.list_project_agent_linked_projects(&hub))?;
    if !linked.iter().any(|id| id == target_project) {
        return Err(blocked());
    }
    if let Some(project) = db_read(state, |db| {
        db.project_agent_managed_worker_project(target_id)
    })? {
        return if project == hub {
            Ok(())
        } else {
            Err(blocked())
        };
    }
    match db_read(state, |db| {
        db.project_agent_task_project_for_thread(target_id)
    })? {
        Some(project) if project == hub => Ok(()),
        _ => Err(blocked()),
    }
}

/// TypeScript `requireAutomationDefinition`: archived definitions count.
fn require_definition(state: &AppState, automation_id: &str) -> Result<Value, ToolFailure> {
    db_read(state, |db| db.get_automation_json(automation_id))?
        .ok_or_else(|| format!("Automation \"{automation_id}\" was not found.").into())
}

/// Why the caller's turn is not an automation run, as TypeScript words it.
enum CallerRun {
    Run(Value),
    NoActiveTurn,
    NotAutomationDispatched,
    TurnNotPartOfRun,
}

impl CallerRun {
    fn into_run(self) -> Result<Value, String> {
        match self {
            Self::Run(run) => Ok(run),
            Self::NoActiveTurn => {
                Err("This operation is only available inside an active automation turn.".into())
            }
            Self::NotAutomationDispatched => {
                Err("The active turn was not dispatched by an automation.".into())
            }
            Self::TurnNotPartOfRun => {
                Err("The active turn was not dispatched by this automation run.".into())
            }
        }
    }
}

/// TypeScript `resolveCallerAutomationRun`: the run that dispatched the caller's turn.
fn resolve_caller_run(state: &AppState, caller: &GatewayCaller) -> Result<CallerRun, ToolFailure> {
    let Some(turn_id) = caller.turn_id.as_deref() else {
        return Ok(CallerRun::NoActiveTurn);
    };
    let Some(run) = db_read(state, |db| {
        db.active_automation_run_for_thread(&caller.thread_id)
    })?
    else {
        return Ok(CallerRun::NotAutomationDispatched);
    };
    if run["turnId"] == turn_id {
        return Ok(CallerRun::Run(run));
    }
    let pending = db_read(state, |db| {
        db.turn_pending_message_id(&caller.thread_id, turn_id)
    })?;
    let same_message = pending
        .flatten()
        .is_some_and(|pending| run["messageId"].as_str() == Some(pending.as_str()));
    Ok(if same_message {
        CallerRun::Run(run)
    } else {
        CallerRun::TurnNotPartOfRun
    })
}

/// TypeScript `assertCallerMayManageAutomation`.
fn assert_caller_may_manage(
    state: &AppState,
    caller_shell: &Value,
    definition: &Value,
    caller: &GatewayCaller,
) -> Result<(), ToolFailure> {
    if definition["sourceThreadId"] == caller_shell["id"] {
        return Ok(());
    }
    // A standalone run executes in a per-run thread that matches neither source nor target.
    if let CallerRun::Run(run) = resolve_caller_run(state, caller)? {
        if run["automationId"] == definition["id"] {
            return Ok(());
        }
    }
    if let Some(target_id) = definition["targetThreadId"].as_str() {
        let target = require_thread_shell(state, target_id)?;
        return assert_caller_may_drive_thread(state, caller_shell, &target);
    }
    Err(format!(
        "Automation \"{}\" was not created by your thread, is not the automation that dispatched your current turn, and has no target thread you can authorize against.",
        definition["id"].as_str().unwrap_or_default()
    )
    .into())
}

async fn feature_rpc(state: &Arc<AppState>, method: &str, payload: Value) -> ToolResult {
    let (tx, _rx) = mpsc::channel(1);
    match crate::rpc::features::handle(state.clone(), method, payload, "agent-gateway".into(), tx)
        .await
    {
        RpcOutcome::Unary(Ok(value)) => Ok(value),
        RpcOutcome::Unary(Err(err)) => Err(ToolFailure::Text(err.message)),
        RpcOutcome::Stream(handle) => {
            handle.abort();
            Err(ToolFailure::Text(format!("{method} is not a request.")))
        }
    }
}

fn result_summary(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.chars().take(RESULT_SUMMARY_MAX_CHARS).collect())
}

fn publish(state: &AppState, event: Value) {
    let _ = state.events.automations.send(event);
}

// --- Tools ---

pub(super) async fn call(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> ToolResult {
    match name {
        "saint_create_automation" => create(state, caller, args).await,
        "saint_list_automations" => list(state, args),
        "saint_view_automation" => view(state, caller, args),
        "saint_update_automation" => update(state, caller, args).await,
        "saint_cancel_automation" => cancel(state, caller, args).await,
        "saint_update_automation_memory" => update_memory(state, caller, args),
        "saint_report_automation_result" => report_result(state, caller, args),
        _ => Err(format!("Unknown tool \"{name}\".").into()),
    }
}

async fn create(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let caller_shell = require_thread_shell(state, &caller.thread_id)?;
    let name = required_string(args, "name")?;
    let prompt = required_string(args, "prompt")?;
    let mode = read_mode(args)?;
    let explicit = decode_schedule(state, args)?;
    if explicit.is_some() && args.get("everyMinutes").is_some() {
        return Err("Arguments \"schedule\" and \"everyMinutes\" are mutually exclusive.".into());
    }
    let every_minutes = read_number(args, "everyMinutes")?
        .unwrap_or(HEARTBEAT_DEFAULT_INTERVAL_MINUTES)
        .max(1.0);
    let (schedule, spacing) = match explicit {
        Some(found) => found,
        None => {
            let schedule = json!({ "type": "interval", "everySeconds": (every_minutes * 60.0).round() as i64 });
            let spacing =
                crate::rpc::features::automation_schedule_spacing_seconds(state, &schedule)
                    .map_err(|err| ToolFailure::Text(err.message))?;
            (schedule, spacing)
        }
    };
    let fast_interval = read_bool(args, "fastInterval")?.unwrap_or(false);
    let fast_schedule = spacing.is_some_and(|s| s < 60.0);
    if fast_schedule && !fast_interval {
        return Err(
            "Sub-minute schedules require explicit \"fastInterval\": true acknowledgement.".into(),
        );
    }
    let continues_thread = matches!(mode.as_str(), "heartbeat" | "dedicated");
    let max_iterations = match read_nullable_positive_integer(args, "maxIterations", false)? {
        Some(explicit) => explicit,
        // A run that keeps appending to one thread is a loop, so it gets a default cap; a fresh
        // thread per run is a recurring task and stays unbounded.
        None if fast_schedule => Some(FAST_INTERVAL_MAX_ITERATIONS),
        None if continues_thread => Some(HEARTBEAT_DEFAULT_MAX_ITERATIONS),
        None => None,
    };
    let stop_after = read_nullable_positive_integer(args, "stopAfterConsecutiveFailures", false)?
        .unwrap_or(Some(STOP_AFTER_CONSECUTIVE_FAILURES));
    let completion_policy =
        decode_completion_policy(args, false)?.unwrap_or_else(|| json!({ "type": "none" }));
    let notification_policy =
        read_notification_policy(args, false)?.unwrap_or_else(|| "all".into());
    let suggested = read_bool(args, "suggested")?.unwrap_or(false);
    let requested_enabled = read_bool(args, "enabled")?;
    if suggested && requested_enabled == Some(true) {
        return Err("Arguments \"suggested\" and \"enabled\" cannot both be true; a suggested automation is created disabled pending review.".into());
    }
    let enabled = requested_enabled.unwrap_or(!suggested);
    let explicit_target = read_model_selection(args, "target")?;
    // A cooldown longer than the schedule spacing would degrade the requested cadence.
    let default_cooldown = match spacing {
        None => HEARTBEAT_COOLDOWN_SECONDS,
        Some(spacing) => HEARTBEAT_COOLDOWN_SECONDS.min(spacing.floor().max(0.0) as i64),
    };
    let cooldown =
        read_number(args, "heartbeatCooldownSeconds")?.unwrap_or(default_cooldown as f64);
    if cooldown.fract() != 0.0 || cooldown < 0.0 {
        return Err("Argument \"heartbeatCooldownSeconds\" must be a non-negative integer.".into());
    }

    let caller_env = caller_shell["envMode"]
        .as_str()
        .unwrap_or("local")
        .to_string();
    let (project_id, target_thread_id, worktree_mode, execution) = if mode == "heartbeat" {
        if args.get("projectId").is_some() || args.get("worktreeMode").is_some() {
            return Err("Arguments \"projectId\" and \"worktreeMode\" cannot be combined with mode \"heartbeat\".".into());
        }
        if explicit_target.is_some() {
            return Err("Argument \"target\" cannot be combined with mode \"heartbeat\": a heartbeat continues its target thread and keeps that thread's provider and model.".into());
        }
        let target_id =
            read_string(args, "targetThreadId", false)?.unwrap_or_else(|| caller.thread_id.clone());
        let target = require_thread_shell(state, &target_id)?;
        if target["id"] != caller_shell["id"] {
            assert_caller_may_drive_thread(state, &caller_shell, &target)?;
        }
        let worktree = if target["envMode"] == "worktree" {
            "worktree"
        } else {
            "local"
        };
        (
            target["projectId"].as_str().unwrap_or_default().to_string(),
            Some(target_id),
            worktree.to_string(),
            target,
        )
    } else {
        if args.get("targetThreadId").is_some() {
            return Err("Argument \"targetThreadId\" is heartbeat-only.".into());
        }
        let caller_project = caller_shell["projectId"].as_str().unwrap_or_default();
        let requested_project = read_string(args, "projectId", false)?;
        if requested_project
            .as_deref()
            .is_some_and(|p| p != caller_project)
        {
            return Err(format!(
                "Automations with mode \"{mode}\" must belong to the caller's project."
            )
            .into());
        }
        let requested_worktree = read_worktree_mode(args)?;
        if caller_env == "worktree" && requested_worktree.as_deref() == Some("local") {
            return Err("A worktree-isolated caller cannot create an automation on the shared local checkout.".into());
        }
        let worktree = match requested_worktree.as_deref() {
            Some("auto") if caller_env == "worktree" => "worktree".to_string(),
            Some(mode) => mode.to_string(),
            None if caller_env == "worktree" => "worktree".to_string(),
            None => "local".to_string(),
        };
        (
            caller_project.to_string(),
            None,
            worktree,
            caller_shell.clone(),
        )
    };

    let model_selection = match explicit_target {
        None => execution["modelSelection"].clone(),
        Some(target) => {
            let root = db_read(state, |db| db.get_project_json(&project_id))?
                .and_then(|p| p["workspaceRoot"].as_str().map(ToString::to_string));
            super::target::resolve(state, &target, root.as_deref())
                .await
                .map_err(ToolFailure::Gateway)?
        }
    };
    let runtime_mode = execution["runtimeMode"]
        .as_str()
        .unwrap_or("approval-required")
        .to_string();
    let mut risks = Vec::new();
    if runtime_mode == "full-access" {
        risks.push("full-access");
    }
    if worktree_mode == "local" || (worktree_mode == "auto" && caller_env != "worktree") {
        risks.push("local-checkout");
    }
    if fast_schedule {
        risks.push("fast-interval");
    }
    let interaction_mode = if execution["interactionMode"] == "plan" {
        "plan"
    } else {
        "default"
    };
    let definition = feature_rpc(
        state,
        "automation.create",
        json!({
            "projectId": project_id,
            "sourceThreadId": caller.thread_id,
            "name": name,
            "prompt": prompt,
            "schedule": schedule,
            "enabled": enabled,
            "modelSelection": model_selection,
            "runtimeMode": runtime_mode,
            "interactionMode": interaction_mode,
            "mode": mode,
            "targetThreadId": target_thread_id,
            "proposalState": if suggested { json!("pending") } else { Value::Null },
            "notificationPolicy": notification_policy,
            "heartbeatCooldownSeconds": cooldown as i64,
            "maxIterations": max_iterations,
            "stopAfterConsecutiveFailures": stop_after,
            "completionPolicy": completion_policy,
            "worktreeMode": worktree_mode,
            "acknowledgedRisks": risks,
        }),
    )
    .await?;
    if suggested {
        surface_proposal(state, &caller.thread_id, &definition).await;
    }
    Ok(json!({
        "automationId": definition["id"],
        "name": definition["name"],
        "mode": definition["mode"],
        "schedule": definition["schedule"],
        "targetThreadId": definition["targetThreadId"],
        "nextRunAt": definition["nextRunAt"],
        "maxIterations": definition["maxIterations"],
        "stopAfterConsecutiveFailures": definition["stopAfterConsecutiveFailures"],
        "proposalState": definition["proposalState"],
        "enabled": definition["enabled"],
        "modelSelection": definition["modelSelection"],
    }))
}

/// Shows a suggested automation in the caller's transcript (TypeScript
/// `buildAutomationProposalActivity`). A failure is logged; the automation already exists.
async fn surface_proposal(state: &Arc<AppState>, caller_thread_id: &str, definition: &Value) {
    let automation_id = definition["id"].as_str().unwrap_or_default();
    let command = json!({
        "type": "thread.activity.append",
        "commandId": format!("agent:{}:automation-proposal", uuid::Uuid::new_v4()),
        "threadId": caller_thread_id,
        "activity": crate::rpc::features::automation_proposal_activity(definition, "pending"),
        "createdAt": crate::rpc::features::now_iso(),
    });
    if let Err(err) = crate::rpc::orchestration::dispatch_command(state.clone(), command).await {
        tracing::warn!(automation_id, error = %err.message, "automation proposal activity could not be surfaced");
    }
}

fn list(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let project = read_string(args, "projectId", false)?;
    let definitions = db_read(state, |db| {
        db.list_automations_full(project.as_deref(), false)
    })?;
    let automations: Vec<Value> = definitions
        .iter()
        .map(|definition| {
            json!({
                "automationId": definition["id"],
                "name": definition["name"],
                "mode": definition["mode"],
                "schedule": definition["schedule"],
                "enabled": definition["enabled"],
                "disabledReason": definition["disabledReason"],
                "proposalState": definition["proposalState"],
                "targetThreadId": definition["targetThreadId"],
                "nextRunAt": definition["nextRunAt"],
                "iterationCount": definition["iterationCount"],
                "maxIterations": definition["maxIterations"],
                "notificationPolicy": definition["notificationPolicy"].as_str().unwrap_or("all"),
                "modelSelection": definition["modelSelection"],
            })
        })
        .collect();
    Ok(json!({ "automations": automations }))
}

fn view(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let automation_id = required_string(args, "automationId")?;
    let caller_shell = require_thread_shell(state, &caller.thread_id)?;
    let definition = require_definition(state, &automation_id)?;
    // Automations that run in their own threads are project resources; heartbeats write into
    // somebody's thread and stay restricted to callers authorized for it.
    let project_scoped =
        definition["mode"] != "heartbeat" && definition["projectId"] == caller_shell["projectId"];
    if !project_scoped {
        assert_caller_may_manage(state, &caller_shell, &definition, caller)?;
    }
    let limit = read_number(args, "runLimit")?
        .unwrap_or(VIEW_DEFAULT_RUNS)
        .round()
        .clamp(1.0, VIEW_MAX_RUNS) as usize;
    let runs = db_read(state, |db| {
        db.list_automation_runs_for_definition(&automation_id, limit)
    })?;
    let memory = db_read(state, |db| db.get_automation_memory_json(&automation_id))?;
    Ok(json!({
        "definition": definition,
        "nextRunAt": definition["nextRunAt"],
        "runs": runs,
        "memoryExcerpt": memory
            .as_ref()
            .map_or_else(|| "(empty)".to_string(), |m| memory_for_envelope(m["content"].as_str().unwrap_or_default())),
        "memoryUpdatedAt": memory.as_ref().map_or(Value::Null, |m| m["updatedAt"].clone()),
    }))
}

async fn update(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let automation_id = required_string(args, "automationId")?;
    let caller_shell = require_thread_shell(state, &caller.thread_id)?;
    let definition = require_definition(state, &automation_id)?;
    assert_caller_may_manage(state, &caller_shell, &definition, caller)?;
    if definition["proposalState"] == "pending" {
        return Err("Pending proposals must be accepted or dismissed by the user before they can be updated.".into());
    }
    let Some((schedule, spacing)) = decode_schedule(state, args)? else {
        return Err("Missing required argument \"schedule\".".into());
    };
    let completion_policy = decode_completion_policy(args, true)?.unwrap_or_default();
    let Some(enabled) = read_bool(args, "enabled")? else {
        return Err("Missing required argument \"enabled\".".into());
    };
    let fast_schedule = spacing.is_some_and(|s| s < 60.0);
    let mut risks: Vec<Value> = definition["acknowledgedRisks"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let acknowledged = risks.iter().any(|r| r == "fast-interval");
    if fast_schedule && !acknowledged && read_bool(args, "fastInterval")? != Some(true) {
        return Err(
            "A newly sub-minute schedule requires explicit \"fastInterval\": true acknowledgement."
                .into(),
        );
    }
    if fast_schedule && !acknowledged {
        risks.push(json!("fast-interval"));
    }
    let max_iterations = read_nullable_positive_integer(args, "maxIterations", true)?
        .ok_or_else(|| ToolFailure::Text("Missing required argument \"maxIterations\".".into()))?;
    let stop_after = read_nullable_positive_integer(args, "stopAfterConsecutiveFailures", true)?
        .ok_or_else(|| {
            ToolFailure::Text("Missing required argument \"stopAfterConsecutiveFailures\".".into())
        })?;
    let notification_policy = read_notification_policy(args, true)?.unwrap_or_default();
    let explicit_target = read_model_selection(args, "target")?;
    if explicit_target.is_some() && definition["mode"] == "heartbeat" {
        return Err(format!("Automation \"{automation_id}\" is a heartbeat that continues its target thread and cannot switch providers or models.").into());
    }
    let mut payload = json!({
        "id": automation_id,
        "name": required_string(args, "name")?,
        "prompt": required_string(args, "prompt")?,
        "schedule": schedule,
        "enabled": enabled,
        "maxIterations": max_iterations,
        "stopAfterConsecutiveFailures": stop_after,
        "notificationPolicy": notification_policy,
        "completionPolicy": completion_policy,
        "acknowledgedRisks": risks,
    });
    if let Some(target) = explicit_target {
        let project_id = definition["projectId"].as_str().unwrap_or_default();
        let root = db_read(state, |db| db.get_project_json(project_id))?
            .and_then(|p| p["workspaceRoot"].as_str().map(ToString::to_string));
        payload["modelSelection"] = super::target::resolve(state, &target, root.as_deref())
            .await
            .map_err(ToolFailure::Gateway)?;
    }
    let updated = feature_rpc(state, "automation.update", payload).await?;
    Ok(json!({ "definition": updated }))
}

async fn cancel(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let automation_id = required_string(args, "automationId")?;
    let mode = read_string(args, "mode", false)?.unwrap_or_else(|| "disable".into());
    if mode != "disable" && mode != "delete" {
        return Err("Argument \"mode\" must be \"disable\" or \"delete\".".into());
    }
    let caller_shell = require_thread_shell(state, &caller.thread_id)?;
    let definition = require_definition(state, &automation_id)?;
    assert_caller_may_manage(state, &caller_shell, &definition, caller)?;
    if mode == "delete" {
        feature_rpc(state, "automation.delete", json!({ "id": automation_id })).await?;
    } else {
        feature_rpc(
            state,
            "automation.update",
            json!({ "id": automation_id, "enabled": false }),
        )
        .await?;
    }
    Ok(json!({ "automationId": automation_id, "stopped": true, "mode": mode }))
}

/// TypeScript `AutomationService.updateMemory`.
fn update_memory(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let automation_id = read_string(args, "automationId", false)?;
    let content = read_memory_content(args)?;
    if content.len() > MEMORY_MAX_BYTES {
        return Err("Automation memory must not exceed 32 KiB.".into());
    }
    let definition = match automation_id {
        None => {
            let run = resolve_caller_run(state, caller)?.into_run().map_err(|message| {
                ToolFailure::Text(format!(
                    "{message} Pass \"automationId\" explicitly outside automation-dispatched turns."
                ))
            })?;
            require_active_definition(state, run["automationId"].as_str().unwrap_or_default())?
        }
        Some(id) => {
            let definition = require_active_definition(state, &id)?;
            let owns = definition["sourceThreadId"] == caller.thread_id
                || definition["targetThreadId"] == caller.thread_id;
            if !owns {
                let run = resolve_caller_run(state, caller)?
                    .into_run()
                    .map_err(ToolFailure::Text)?;
                if run["automationId"] != definition["id"] {
                    return Err("The active turn does not belong to this automation.".into());
                }
            }
            definition
        }
    };
    let id = definition["id"].as_str().unwrap_or_default().to_string();
    let memory = db_read(state, |db| db.upsert_automation_memory(&id, &content))?;
    publish(
        state,
        json!({ "type": "memory-upserted", "memory": memory }),
    );
    Ok(json!({ "memory": memory }))
}

/// TypeScript `requireDefinition`: an archived automation is gone for its runs.
fn require_active_definition(state: &AppState, automation_id: &str) -> Result<Value, ToolFailure> {
    let definition = db_read(state, |db| db.get_automation_json(automation_id))?
        .ok_or_else(|| ToolFailure::Text("Automation was not found.".into()))?;
    if !definition["archivedAt"].is_null() {
        return Err("Automation has been deleted.".into());
    }
    Ok(definition)
}

/// TypeScript `AutomationService.reportResult`.
fn report_result(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let decision = required_string(args, "decision")?;
    if decision != "notify" && decision != "silent" {
        return Err("Argument \"decision\" must be \"notify\" or \"silent\".".into());
    }
    let title = match args.get("title") {
        Some(_) => Some(required_string(args, "title")?),
        None => None,
    };
    let summary = match args.get("summary") {
        Some(_) => Some(required_string(args, "summary")?),
        None => None,
    };
    let run = resolve_caller_run(state, caller)?
        .into_run()
        .map_err(ToolFailure::Text)?;
    let mut result = run["result"].as_object().cloned().unwrap_or_else(|| {
        let mut base = Map::new();
        base.insert("outcome".into(), json!("unknown"));
        base.insert("summary".into(), Value::Null);
        base.insert("unread".into(), json!(false));
        base.insert("archivedAt".into(), Value::Null);
        base
    });
    result.insert("decision".into(), json!(decision));
    if let Some(title) = title.filter(|t| !t.is_empty()) {
        result.insert("title".into(), json!(title));
    }
    if let Some(summary) = summary {
        result.insert("summary".into(), json!(result_summary(&summary)));
    }
    result.insert("unread".into(), json!(false));
    let run_id = run["id"].as_str().unwrap_or_default().to_string();
    let updated = db_read(state, |db| {
        db.set_automation_run_result(&run_id, &Value::Object(result))
    })?
    .ok_or_else(|| ToolFailure::Text("Failed to report automation result.".into()))?;
    publish(state, json!({ "type": "run-upserted", "run": updated }));
    Ok(json!({
        "automationId": updated["automationId"],
        "runId": updated["id"],
        "decision": updated["result"]["decision"].as_str().unwrap_or(&decision),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::agent_gateway::{self, GatewayCaller};
    use crate::rpc::features::tests::{gate_project, test_state};

    fn text_of(result: &Value) -> String {
        result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    fn body_of(result: &Value) -> Value {
        assert_ne!(result["isError"], true, "{result}");
        serde_json::from_str(&text_of(result)).unwrap()
    }

    /// A local thread in project `p-1` whose turn `turn-1` is running, with message `m-1`.
    fn seed_running_thread(state: &Arc<AppState>) {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        let now = crate::rpc::features::now_iso();
        db.upsert_thread(
            "t-1",
            "p-1",
            "Caller",
            r#"{"provider":"codex","model":"gpt-6-astra"}"#,
            "approval-required",
            "default",
            None,
            None,
            "local",
            &now,
            &now,
        )
        .unwrap();
        db.upsert_projection_turn(
            "t-1",
            "turn-1",
            Some("m-1"),
            None,
            "running",
            &now,
            Some(&now),
            None,
            None,
            None,
            None,
            "[]",
        )
        .unwrap();
        db.update_thread_latest_turn("t-1", Some("turn-1"), &now)
            .unwrap();
    }

    async fn call_tool(state: &Arc<AppState>, turn: &str, name: &str, args: Value) -> Value {
        let caller = GatewayCaller {
            thread_id: "t-1".into(),
            turn_id: Some(turn.into()),
            workspace_write: false,
            background_turn: None,
        };
        agent_gateway::call(state, Some(&caller), name, args)
            .await
            .expect("gateway tool")
    }

    #[tokio::test]
    async fn an_agent_manages_its_automation_and_its_run_reports_back() {
        let (state, tmp) = test_state();
        gate_project(&state, &tmp);
        seed_running_thread(&state);

        let missing = call_tool(&state, "turn-1", "saint_create_automation", json!({})).await;
        assert_eq!(missing["isError"], true);
        assert_eq!(text_of(&missing), "Missing required argument \"name\".");

        let stale = call_tool(
            &state,
            "turn-0",
            "saint_create_automation",
            json!({ "name": "n", "prompt": "p" }),
        )
        .await;
        assert_eq!(body_of_error(&stale)["code"], "caller_turn_inactive");

        let created = body_of(
            &call_tool(
                &state,
                "turn-1",
                "saint_create_automation",
                json!({ "name": "Nightly", "prompt": "Check CI", "mode": "standalone", "everyMinutes": 10, "suggested": true }),
            )
            .await,
        );
        let id = created["automationId"].as_str().unwrap().to_string();
        assert_eq!(created["mode"], "standalone");
        assert_eq!(
            created["schedule"],
            json!({ "type": "interval", "everySeconds": 600 })
        );
        assert_eq!(created["enabled"], false);
        assert_eq!(created["proposalState"], "pending");
        assert_eq!(created["maxIterations"], Value::Null);
        assert_eq!(created["stopAfterConsecutiveFailures"], 3);
        assert_eq!(created["modelSelection"]["model"], "gpt-6-astra");
        let activities = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .list_thread_activities_json("t-1")
            .unwrap();
        let proposal = activities
            .iter()
            .find(|a| a["id"] == format!("automation-proposal:{id}"))
            .expect("proposal activity");
        assert_eq!(proposal["kind"], "automation.created");
        assert_eq!(proposal["summary"], "Suggested automation: Nightly");
        assert_eq!(proposal["payload"]["cadenceLabel"], "Every 10m");
        assert_eq!(proposal["payload"]["proposalState"], "pending");

        let listed =
            body_of(&call_tool(&state, "turn-1", "saint_list_automations", json!({})).await);
        assert_eq!(listed["automations"][0]["automationId"], id.as_str());
        assert_eq!(listed["automations"][0]["notificationPolicy"], "all");

        let viewed = body_of(
            &call_tool(
                &state,
                "turn-1",
                "saint_view_automation",
                json!({ "automationId": id }),
            )
            .await,
        );
        assert_eq!(viewed["memoryExcerpt"], "(empty)");
        assert_eq!(viewed["runs"], json!([]));

        let pending = call_tool(
            &state,
            "turn-1",
            "saint_update_automation",
            json!({ "automationId": id }),
        )
        .await;
        assert_eq!(
            text_of(&pending),
            "Pending proposals must be accepted or dismissed by the user before they can be updated."
        );

        // Memory: outside a run the caller names the automation; it created it, so it may.
        let unnamed = call_tool(
            &state,
            "turn-1",
            "saint_update_automation_memory",
            json!({ "memory": "x" }),
        )
        .await;
        assert_eq!(
            text_of(&unnamed),
            "The active turn was not dispatched by an automation. Pass \"automationId\" explicitly outside automation-dispatched turns."
        );
        let memory = body_of(
            &call_tool(
                &state,
                "turn-1",
                "saint_update_automation_memory",
                json!({ "automationId": id, "memory": "seen build 41" }),
            )
            .await,
        );
        assert_eq!(memory["memory"]["content"], "seen build 41");
        let too_big = call_tool(
            &state,
            "turn-1",
            "saint_update_automation_memory",
            json!({ "automationId": id, "memory": "a".repeat(MEMORY_MAX_BYTES + 1) }),
        )
        .await;
        assert_eq!(
            text_of(&too_big),
            "Automation memory must not exceed 32 KiB."
        );

        // Reporting needs the run that dispatched this turn (matched by its message).
        let unreported = call_tool(
            &state,
            "turn-1",
            "saint_report_automation_result",
            json!({ "decision": "silent" }),
        )
        .await;
        assert_eq!(
            text_of(&unreported),
            "The active turn was not dispatched by an automation."
        );
        let run_id = {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.create_automation_run(
                "run-1",
                &id,
                "p-1",
                Some("t-1"),
                None,
                "running",
                None,
                None,
                Some("m-1"),
                "{}",
            )
            .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let mut runs = state.events.automations.subscribe();
        let reported = body_of(
            &call_tool(
                &state,
                "turn-1",
                "saint_report_automation_result",
                json!({ "decision": "silent", "summary": "  nothing new  " }),
            )
            .await,
        );
        assert_eq!(
            reported,
            json!({ "automationId": id, "runId": run_id, "decision": "silent" })
        );
        let event = runs.try_recv().unwrap();
        assert_eq!(event["type"], "run-upserted");
        assert_eq!(event["run"]["result"]["summary"], "nothing new");
        assert_eq!(event["run"]["result"]["decision"], "silent");

        let cancelled = body_of(
            &call_tool(
                &state,
                "turn-1",
                "saint_cancel_automation",
                json!({ "automationId": id, "mode": "delete" }),
            )
            .await,
        );
        assert_eq!(
            cancelled,
            json!({ "automationId": id, "stopped": true, "mode": "delete" })
        );

        // Resolving a suggestion rewrites its row in the thread that suggested it.
        let second = body_of(
            &call_tool(
                &state,
                "turn-1",
                "saint_create_automation",
                json!({ "name": "Weekly", "prompt": "p", "mode": "standalone", "suggested": true }),
            )
            .await,
        );
        let second = second["automationId"].as_str().unwrap().to_string();
        super::feature_rpc(
            &state,
            "automation.resolveProposal",
            json!({ "automationId": second, "resolution": "dismissed" }),
        )
        .await
        .unwrap();
        let activities = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .list_thread_activities_json("t-1")
            .unwrap();
        let row = activities
            .iter()
            .rev()
            .find(|a| a["id"] == format!("automation-proposal:{second}"))
            .expect("proposal row");
        assert_eq!(row["summary"], "Dismissed automation: Weekly");
        assert_eq!(row["payload"]["proposalState"], "dismissed");
        let _ = std::fs::remove_dir_all(tmp);
    }

    fn body_of_error(result: &Value) -> Value {
        assert_eq!(result["isError"], true, "{result}");
        serde_json::from_str::<Value>(&text_of(result)).unwrap()["error"].clone()
    }

    #[test]
    fn definitions_keep_typescript_names_and_rules() {
        let tools = tools();
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t.definition["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "saint_create_automation",
                "saint_list_automations",
                "saint_view_automation",
                "saint_update_automation",
                "saint_cancel_automation",
                "saint_update_automation_memory",
                "saint_report_automation_result",
            ]
        );
        let list = &tools[1];
        assert_eq!(list.required_capability, "thread:read");
        assert!(!list.requires_active_turn);
        assert!(tools[0].requires_active_turn);
        assert_eq!(tools[0].required_capability, "automation:write");
        assert!(tools[0].definition.get("requiredCapability").is_none());
        assert_eq!(
            tools[6].definition["inputSchema"]["properties"]["decision"]["enum"],
            json!(["notify", "silent"])
        );
        // Only a token minted for a provider turn sees them.
        let (state, tmp) = test_state();
        assert!(agent_gateway::definitions(&state, None).is_empty());
        let caller = GatewayCaller {
            thread_id: "t".into(),
            turn_id: None,
            workspace_write: false,
            background_turn: None,
        };
        // Hidden groups are left out of `tools/list` and reached through the dispatcher.
        let listed = agent_gateway::definitions(&state, Some(&caller));
        assert_eq!(listed.len(), 27);
        assert_eq!(listed[25]["name"], "saint_tools");
        assert_eq!(listed[26]["name"], "saint_tool_call");
        assert!(listed.iter().all(|tool| {
            let name = tool["name"].as_str().unwrap();
            !name.contains("kanban")
                && !name.starts_with("saint_project_")
                && name != "saint_fork_continue"
        }));
        let served: Vec<Value> = agent_gateway::permitted_tools(&state, &caller)
            .iter()
            .map(|tool| tool.definition.clone())
            .collect();
        // TypeScript order: 6 thread reads, 4 diagnostics, 2 creations, 6 thread writes,
        // 7 automations, flows, Sap, the 13 browser tools and the E2E workflow, the 9 editor tools, the 4 read-only fast file tools, 8 kanban tools and the rest, then the project agent and
        // Hub tools.
        assert_eq!(served.len(), 89);
        assert_eq!(served[74]["name"], "saint_project_get_overview");
        assert_eq!(served[79]["name"], "saint_project_context");
        assert_eq!(served[85]["name"], "saint_project_list_threads");
        assert_eq!(served[86]["name"], "saint_hub_list_work");
        assert_eq!(served[88]["name"], "saint_hub_cancel_work");
        assert_eq!(served[73]["name"], "saint_show_visual");
        assert_eq!(served[30]["name"], "saint_ask");
        assert_eq!(served[72]["name"], "saint_update_todo");
        assert_eq!(served[35]["name"], "browser_status");
        assert_eq!(served[48]["name"], "saint_e2e_review");
        assert_eq!(served[49]["name"], "saint_lsp_diagnostics");
        assert_eq!(served[54]["name"], "saint_debug_start");
        assert_eq!(served[57]["name"], "saint_debug_poll");
        assert_eq!(served[58]["name"], "saint_repo_map");
        assert_eq!(served[61]["name"], "saint_batch");
        assert_eq!(served[62]["name"], "saint_read_kanban_board");
        assert_eq!(served[69]["name"], "saint_set_kanban_goal");
        assert_eq!(served[0]["name"], "saint_context");
        assert_eq!(served[1]["name"], "saint_capabilities");
        assert_eq!(served[6]["name"], "saint_read_thread_activity");
        assert_eq!(served[9]["name"], "saint_diagnose_thread");
        assert_eq!(served[10]["name"], "saint_create_threads");
        assert_eq!(served[11]["name"], "saint_create_thread");
        assert_eq!(served[12]["name"], "saint_send_message");
        assert_eq!(served[13]["name"], "saint_interrupt_thread");
        assert_eq!(served[17]["name"], "saint_set_thread_goal");
        assert_eq!(served[18]["name"], "saint_create_automation");
        assert_eq!(served[25]["name"], "saint_flow_templates");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn envelope_memory_keeps_the_newest_8_kib_on_a_char_boundary() {
        assert_eq!(memory_for_envelope(""), "(empty)");
        assert_eq!(memory_for_envelope("short"), "short");
        let long = format!("{}{}", "é".repeat(5000), "tail");
        let cut = memory_for_envelope(&long);
        assert!(cut.starts_with(MEMORY_TRUNCATION_MARKER));
        assert!(cut.ends_with("tail"));
        assert!(cut.len() <= MEMORY_INJECTION_MAX_BYTES);
    }

    #[test]
    fn cadence_labels_match_typescript() {
        use crate::rpc::features::automation_cadence_label as cadence_label;
        assert_eq!(
            cadence_label(&json!({"type":"interval","everySeconds":300})),
            "Every 5m"
        );
        assert_eq!(
            cadence_label(&json!({"type":"interval","everySeconds":45})),
            "Every 45s"
        );
        assert_eq!(
            cadence_label(&json!({"type":"weekly","dayOfWeek":2,"timeOfDay":"09:00"})),
            "Weekly on day 2 at 09:00"
        );
    }
}
