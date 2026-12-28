//! Project Agent / Group Coordinator RPC service (`projectAgent.*` and `projectAgent.library.*`).
//!
//! Backed by SQLite (`saint-sqlite::repo_project_agent`) and the git-versioned
//! library store (`crate::project_agent_library`). Every mutation validates inputs,
//! honors idempotency receipts (`requestId`), persists durably, and publishes
//! typed `ProjectAgentStreamEvent` messages on `EventBus::project_agent`.

use std::path::{Path, PathBuf};

use chrono::Utc;
use saint_sqlite::repo_features::{AutomationCreateParams, AutomationUpdateParams};
use saint_sqlite::repo_project_agent::{
    default_project_agent_limits_json, ProjectAgentConfigFullParams,
    PROJECT_AGENT_SEED_INSTRUCTIONS,
};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::project_agent_library as lib;
use crate::rpc_ws::RpcError;
use crate::AppState;

#[path = "project_agent_wake.rs"]
pub(crate) mod wake;
#[path = "project_agent_worker_monitor.rs"]
mod worker_monitor;

#[path = "project_agent_playbook.rs"]
pub(crate) mod playbook;

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn req_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::with_code(format!("{key} is required"), "INVALID_INPUT"))
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn publish_event(state: &AppState, event: Value) {
    let _ = state.events.project_agent.send(event);
}

/// Activity rows an overview carries (TypeScript `buildOverview` lists 8).
const OVERVIEW_RECENT_OUTCOMES: usize = 8;

pub(crate) fn build_overview(state: &AppState, project_id: &str) -> Result<Value, RpcError> {
    with_db(state, |guard| read_overview(guard, project_id))
}

fn read_overview(guard: &saint_sqlite::SqliteStore, project_id: &str) -> Result<Value, RpcError> {
    let cfg = guard
        .get_project_agent_config_row(project_id)
        .map_err(|e| RpcError::new(e.to_string()))?;
    let linked = guard
        .list_project_agent_linked_projects(project_id)
        .map_err(|e| RpcError::new(e.to_string()))?;
    let goal = guard
        .get_active_project_agent_goal(project_id)
        .map_err(|e| RpcError::new(e.to_string()))?;
    let digest = guard
        .get_project_agent_digest(project_id)
        .map_err(|e| RpcError::new(e.to_string()))?;
    let blockers = guard
        .list_project_agent_blockers(project_id)
        .map_err(|e| RpcError::new(e.to_string()))?;
    let (recent_outcomes, _) = guard
        .list_project_agent_activity(project_id, None, OVERVIEW_RECENT_OUTCOMES)
        .map_err(|e| RpcError::new(e.to_string()))?;
    let workers = guard
        .list_project_agent_managed_workers(project_id)
        .map_err(|e| RpcError::new(e.to_string()))?;
    let hub_work_items = guard
        .list_project_agent_work_items(project_id)
        .map_err(|e| RpcError::new(e.to_string()))?;

    let (configured, config_val, coordinator_status) = match cfg {
        Some(ref c) => (
            true,
            c.to_contract_json(),
            guard
                .project_agent_coordinator_status(c)
                .map_err(|e| RpcError::new(e.to_string()))?,
        ),
        None => (false, Value::Null, "unconfigured"),
    };

    Ok(json!({
        "projectId": project_id,
        "configured": configured,
        "config": config_val,
        "linkedProjectIds": linked,
        "goal": goal,
        "digest": digest,
        "blockers": blockers,
        "recentOutcomes": recent_outcomes,
        "coordinatorStatus": coordinator_status,
        "workers": workers,
        "hubWorkItems": hub_work_items,
    }))
}

/// Subscribe under the same SQLite lock as the snapshot so that a concurrent
/// writer cannot publish between the initial read and receiver registration.
pub(crate) fn subscribe_with_snapshot(
    state: &AppState,
    project_id: &str,
) -> Result<(Value, tokio::sync::broadcast::Receiver<Value>), RpcError> {
    require_hub(state, project_id)?;
    with_db(state, |guard| {
        let overview = read_overview(guard, project_id)?;
        let rx = state.events.project_agent.subscribe();
        Ok((json!({"type":"snapshot","overview":overview}), rx))
    })
}

fn require_project_exists(state: &AppState, project_id: &str) -> Result<Value, RpcError> {
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let guard = db
        .lock()
        .map_err(|_| RpcError::new("Database lock poisoned"))?;
    guard
        .get_project_json(project_id)
        .map_err(|e| RpcError::new(e.to_string()))?
        .ok_or_else(|| {
            RpcError::with_code(
                format!("Project '{project_id}' was not found."),
                "NOT_FOUND",
            )
        })
}

fn require_hub(state: &AppState, project_id: &str) -> Result<Value, RpcError> {
    let project = require_project_exists(state, project_id)?;
    if project["kind"] != "group" {
        return Err(RpcError::with_code(
            "The coordinator is only available on hubs.",
            "INVALID_INPUT",
        ));
    }
    Ok(project)
}

struct ResolvedLibrary {
    root: PathBuf,
    is_managed: bool,
    remote_url: Option<String>,
    push_on_change: bool,
}

fn resolve_group_library(state: &AppState, project_id: &str) -> Result<ResolvedLibrary, RpcError> {
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let guard = db
        .lock()
        .map_err(|_| RpcError::new("Database lock poisoned"))?;
    let cfg = guard
        .get_project_agent_config_row(project_id)
        .map_err(|e| RpcError::new(e.to_string()))?;
    if cfg.is_none()
        && guard
            .get_project_json(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .is_none()
    {
        return Err(RpcError::with_code(
            format!("Project '{project_id}' was not found."),
            "NOT_FOUND",
        ));
    }
    let custom_path = cfg.as_ref().and_then(|c| c.library_path.as_deref());
    let is_custom = custom_path.is_some();
    let root = lib::resolve_library_root(&state.config.state_dir, project_id, custom_path)?;
    lib::assert_library_root_location(
        &root,
        &state.config.state_dir,
        &state.config.groups_workspace_root,
        &state.config.studio_workspace_root,
        is_custom,
        project_id,
    )?;
    Ok(ResolvedLibrary {
        root,
        is_managed: !is_custom,
        remote_url: cfg.as_ref().and_then(|c| c.library_remote_url.clone()),
        push_on_change: cfg.as_ref().is_some_and(|c| c.library_push_on_change),
    })
}

fn replay_receipt(state: &AppState, request_id: &str) -> Result<Option<Value>, RpcError> {
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let guard = db
        .lock()
        .map_err(|_| RpcError::new("Database lock poisoned"))?;
    Ok(guard
        .get_project_agent_receipt(request_id)
        .map_err(|e| RpcError::new(e.to_string()))?
        .map(|(_, val)| val))
}

fn save_receipt(
    state: &AppState,
    request_id: &str,
    project_id: &str,
    operation: &str,
    result: &Value,
) {
    if let Some(db) = state.db.as_ref() {
        if let Ok(guard) = db.lock() {
            if let Err(err) =
                guard.put_project_agent_receipt(request_id, project_id, operation, result)
            {
                tracing::warn!("Could not record the receipt of {operation}: {err}");
            }
        }
    }
}

/// Dispatches all `projectAgent.*` and `projectAgent.library.*` RPC methods.
pub async fn handle(state: &AppState, method: &str, params: Value) -> Result<Value, RpcError> {
    if matches!(
        method,
        "projectAgent.getOverview"
            | "projectAgent.listActivity"
            | "projectAgent.listDocuments"
            | "projectAgent.listTasks"
            | "projectAgent.listThreadIndex"
    ) || method.starts_with("projectAgent.library.")
    {
        require_hub(state, req_str(&params, "projectId")?)?;
    }
    match method {
        "projectAgent.getOverview" => {
            let project_id = req_str(&params, "projectId")?;
            build_overview(state, project_id)
        }
        "projectAgent.listSummaries" => {
            let db = state
                .db
                .as_ref()
                .ok_or_else(|| RpcError::new("Database unavailable"))?;
            let guard = db
                .lock()
                .map_err(|_| RpcError::new("Database lock poisoned"))?;
            let summaries = guard
                .list_project_agent_summaries_full()
                .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "summaries": summaries }))
        }
        "projectAgent.configure" => handle_configure(state, params).await,
        "projectAgent.delete" => handle_delete(state, params).await,
        "projectAgent.linkProject" => handle_link_project(state, params, true),
        "projectAgent.unlinkProject" => handle_link_project(state, params, false),
        "projectAgent.pause" => handle_lifecycle(state, params, HubLifecycle::Pause).await,
        "projectAgent.resume" => handle_lifecycle(state, params, HubLifecycle::Resume).await,
        "projectAgent.archive" => handle_lifecycle(state, params, HubLifecycle::Archive).await,
        "projectAgent.unarchive" => handle_lifecycle(state, params, HubLifecycle::Unarchive).await,
        "projectAgent.restartCoordinator" => handle_restart_coordinator(state, params).await,

        // Goals
        "projectAgent.startGoal" => handle_start_goal(state, params),
        "projectAgent.updateGoal" => handle_update_goal(state, params),
        "projectAgent.pauseGoal" => {
            handle_goal_status(state, params, "paused", "goal-paused").await
        }
        "projectAgent.resumeGoal" => {
            handle_goal_status(state, params, "active", "goal-resumed").await
        }
        "projectAgent.stopGoal" => {
            // A disconnected WebSocket aborts its RPC task. Keep the goal transition,
            // worker interrupts and replay receipt together under server ownership.
            let state = state.clone();
            tokio::spawn(async move {
                handle_goal_status(&state, params, "stopped", "goal-stopped").await
            })
            .await
            .map_err(|e| RpcError::new(format!("Goal stop task failed: {e}")))?
        }

        // Tasks & Evidence
        "projectAgent.listTasks" => {
            let project_id = req_str(&params, "projectId")?;
            let goal_id = opt_str(&params, "goalId");
            let cursor = opt_str(&params, "cursor");
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(50);
            let include_archived = params
                .get("includeArchived")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let db = state
                .db
                .as_ref()
                .ok_or_else(|| RpcError::new("Database unavailable"))?;
            let guard = db
                .lock()
                .map_err(|_| RpcError::new("Database lock poisoned"))?;
            let (tasks, next_cursor) = guard
                .list_project_agent_tasks(project_id, goal_id, cursor, limit, include_archived)
                .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "tasks": tasks, "nextCursor": next_cursor }))
        }
        "projectAgent.createTask" => handle_create_task(state, params),
        "projectAgent.updateTask" => handle_update_task(state, params),
        "projectAgent.listEvidence" => {
            let project_id = req_str(&params, "projectId")?;
            let task_id = req_str(&params, "taskId")?;
            let db = state
                .db
                .as_ref()
                .ok_or_else(|| RpcError::new("Database unavailable"))?;
            let guard = db
                .lock()
                .map_err(|_| RpcError::new("Database lock poisoned"))?;
            let evidence = guard
                .list_project_agent_evidence(project_id, task_id)
                .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "evidence": evidence }))
        }

        // Documents
        "projectAgent.listDocuments" => {
            let project_id = req_str(&params, "projectId")?;
            let prefix = opt_str(&params, "prefix");
            let db = state
                .db
                .as_ref()
                .ok_or_else(|| RpcError::new("Database unavailable"))?;
            let guard = db
                .lock()
                .map_err(|_| RpcError::new("Database lock poisoned"))?;
            let documents = guard
                .list_project_agent_documents(project_id, prefix)
                .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "documents": documents }))
        }
        "projectAgent.readDocument" => {
            let project_id = req_str(&params, "projectId")?;
            let logical_path = req_str(&params, "logicalPath")?;
            let revision = params.get("revision").and_then(Value::as_i64);
            crate::project_agent_documents::read_document(
                state,
                &crate::project_agent_documents::Actor::USER,
                project_id,
                logical_path,
                revision,
            )
        }
        "projectAgent.writeDocument" => handle_write_document(state, params),
        "projectAgent.exportDocuments" => handle_export_documents(state, params),

        // Activity, Thread index, Digest, Worker resolution
        "projectAgent.listActivity" => {
            let project_id = req_str(&params, "projectId")?;
            let cursor = opt_str(&params, "cursor");
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(50);
            let db = state
                .db
                .as_ref()
                .ok_or_else(|| RpcError::new("Database unavailable"))?;
            let guard = db
                .lock()
                .map_err(|_| RpcError::new("Database lock poisoned"))?;
            let (activity, next_cursor) = guard
                .list_project_agent_activity(project_id, cursor, limit)
                .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "activity": activity, "nextCursor": next_cursor }))
        }
        "projectAgent.listThreadIndex" => {
            let project_id = req_str(&params, "projectId")?;
            let db = state
                .db
                .as_ref()
                .ok_or_else(|| RpcError::new("Database unavailable"))?;
            let guard = db
                .lock()
                .map_err(|_| RpcError::new("Database lock poisoned"))?;
            let threads = guard
                .list_project_agent_thread_index(project_id)
                .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "threads": threads }))
        }
        "projectAgent.excludeThread" => handle_exclude_thread(state, params),
        "projectAgent.backfillSummaries" => handle_refresh_digest(state, params, true).await,
        "projectAgent.refreshDigest" => handle_refresh_digest(state, params, false).await,
        "projectAgent.resolveWorker" => handle_resolve_worker(state, params),

        // Git-versioned Library
        "projectAgent.library.list" => handle_library_list(state, params).await,
        "projectAgent.library.mkdir" => handle_library_mkdir(state, params).await,
        "projectAgent.library.rename" => handle_library_rename(state, params).await,
        "projectAgent.library.delete" => handle_library_delete(state, params).await,
        "projectAgent.library.history" => handle_library_history(state, params).await,
        "projectAgent.library.restore" => handle_library_restore(state, params).await,
        "projectAgent.library.status" => handle_library_status(state, params).await,

        _ => Err(RpcError::with_code(
            format!("Unsupported method: {method}"),
            "METHOD_NOT_FOUND",
        )),
    }
}

async fn handle_configure(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    let project = require_hub(state, project_id)?;

    let model_selection = params
        .get("coordinatorModelSelection")
        .filter(|v| v.is_object())
        .ok_or_else(|| {
            RpcError::with_code(
                "Coordinator: Select a coordinator model and effort.",
                "INVALID_INPUT",
            )
        })?;
    crate::rpc::validate_effort_value(model_selection, "Coordinator")?;
    if let Some(worker_ms) = params.pointer("/workerRouting/modelSelection") {
        crate::rpc::validate_effort_value(worker_ms, "Thread default")?;
    }
    let model_selection_json =
        serde_json::to_string(model_selection).map_err(|e| RpcError::new(e.to_string()))?;

    let existing_cfg = {
        let db = state
            .db
            .as_ref()
            .ok_or_else(|| RpcError::new("Database unavailable"))?;
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        guard
            .get_project_agent_config_row(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?
    };

    let coordinator_name = opt_str(&params, "coordinatorName")
        .map(ToString::to_string)
        .or_else(|| existing_cfg.as_ref().map(|c| c.coordinator_name.clone()))
        .or_else(|| {
            project["title"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| "Coordinator".to_string());
    let limits_json = match params.get("limits").filter(|v| v.is_object()) {
        Some(v) => serde_json::to_string(v)
            .unwrap_or_else(|_| default_project_agent_limits_json().to_string()),
        None => existing_cfg
            .as_ref()
            .map(|c| c.limits.to_string())
            .unwrap_or_else(|| default_project_agent_limits_json().to_string()),
    };
    let capture_enabled = params
        .get("captureEnabled")
        .and_then(Value::as_bool)
        .or_else(|| existing_cfg.as_ref().map(|c| c.capture_enabled))
        .unwrap_or(true);
    let provider_options_json = match params.get("coordinatorProviderOptions") {
        Some(v) if v.is_object() => Some(v.to_string()),
        Some(Value::Null) => None,
        _ => existing_cfg.as_ref().and_then(|c| {
            c.coordinator_provider_options
                .as_ref()
                .map(Value::to_string)
        }),
    };
    let worker_routing_json = match params.get("workerRouting") {
        Some(v) if v.is_object() => Some(v.to_string()),
        Some(Value::Null) => None,
        _ => existing_cfg
            .as_ref()
            .and_then(|c| c.worker_routing.as_ref().map(Value::to_string)),
    };
    let goal = match params.get("goal") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) => None,
        _ => existing_cfg.as_ref().and_then(|c| c.goal.clone()),
    };
    let icon = match params.get("icon") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Null) => None,
        _ => existing_cfg.as_ref().and_then(|c| c.icon.clone()),
    };
    let coordinator_icon = match params.get("coordinatorIcon") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Null) => None,
        _ => existing_cfg
            .as_ref()
            .and_then(|c| c.coordinator_icon.clone()),
    };
    let coordinator_color = match params.get("coordinatorColor") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Null) => None,
        _ => existing_cfg
            .as_ref()
            .and_then(|c| c.coordinator_color.clone()),
    };
    let auto_memory_enabled = params
        .get("autoMemoryEnabled")
        .and_then(Value::as_bool)
        .or_else(|| existing_cfg.as_ref().map(|c| c.auto_memory_enabled))
        .unwrap_or(false);
    let library_path = match params.get("libraryPath") {
        Some(Value::String(s)) if !s.trim().is_empty() => {
            let candidate =
                lib::resolve_library_root(&state.config.state_dir, project_id, Some(s))?;
            lib::assert_library_root_location(
                &candidate,
                &state.config.state_dir,
                &state.config.groups_workspace_root,
                &state.config.studio_workspace_root,
                true,
                project_id,
            )?;
            Some(candidate.to_string_lossy().into_owned())
        }
        Some(Value::Null) => None,
        _ => existing_cfg.as_ref().and_then(|c| c.library_path.clone()),
    };
    let library_remote_url = match params.get("libraryRemoteUrl") {
        Some(Value::String(s)) if !s.trim().is_empty() => {
            if !lib::is_valid_library_remote_url(s) {
                return Err(RpcError::with_code(
                    "Invalid libraryRemoteUrl: must be https://, ssh://, or git@host:path.",
                    "INVALID_INPUT",
                ));
            }
            Some(s.trim().to_string())
        }
        Some(Value::Null) => None,
        _ => existing_cfg
            .as_ref()
            .and_then(|c| c.library_remote_url.clone()),
    };
    let library_push_on_change = params
        .get("libraryPushOnChange")
        .and_then(Value::as_bool)
        .or_else(|| existing_cfg.as_ref().map(|c| c.library_push_on_change))
        .unwrap_or(false);
    let expected_revision = params.get("expectedRevision").and_then(Value::as_i64);
    let imported_instructions = params.get("importedInstructions").and_then(Value::as_str);

    let project_title = project["title"].as_str().unwrap_or_default().to_string();
    let is_first_configure = existing_cfg.is_none();

    // Coordinator thread: reuse the configured one; on a first configure adopt a
    // thread a failed earlier attempt already created, else create it through
    // orchestration so clients receive the thread events.
    let coordinator_thread_id = match existing_cfg.as_ref() {
        Some(c) => c.coordinator_thread_id.clone(),
        None => {
            let fallback_title = format!("{project_title} Coordinator");
            let reusable = with_db(state, |guard| {
                guard
                    .list_threads(Some(project_id))
                    .map_err(|e| RpcError::new(e.to_string()))
            })?
            .into_iter()
            .find(|t| t.title == coordinator_name || t.title == fallback_title)
            .map(|t| t.thread_id);
            match reusable {
                Some(id) => id,
                None => {
                    let thread_id = Uuid::new_v4().to_string();
                    crate::rpc::orchestration::dispatch_command(
                        std::sync::Arc::new(state.clone()),
                        json!({
                            "type": "thread.create",
                            "commandId": format!("cmd-{}", Uuid::new_v4()),
                            "threadId": thread_id,
                            "projectId": project_id,
                            "title": coordinator_name,
                            "modelSelection": model_selection,
                            "runtimeMode": "approval-required",
                            "interactionMode": "default",
                            "envMode": "local",
                            "branch": null,
                            "worktreePath": null,
                            "createdAt": now_iso(),
                        }),
                    )
                    .await
                    .map_err(|e| {
                        RpcError::new(format!(
                            "Failed to create coordinator thread: {}",
                            e.message
                        ))
                    })?;
                    thread_id
                }
            }
        }
    };

    let cfg = with_db(state, |guard| {
        // Same idempotency for the heartbeat automation: adopt one a past attempt created.
        let automation_id = match existing_cfg.as_ref().and_then(|c| c.automation_id.clone()) {
            Some(id) => Some(id),
            None => guard
                .list_automations_full(Some(project_id), false)
                .map_err(|e| RpcError::new(e.to_string()))?
                .into_iter()
                .find(|d| {
                    d["mode"] == "heartbeat"
                        && d.pointer("/schedule/type").and_then(Value::as_str)
                            == Some("project-event")
                        && d["sourceThreadId"].as_str() == Some(coordinator_thread_id.as_str())
                })
                .and_then(|d| d["id"].as_str().map(ToString::to_string)),
        };
        let cfg = guard
            .upsert_project_agent_config_full(
                &ProjectAgentConfigFullParams {
                    project_id: project_id.to_string(),
                    coordinator_thread_id: coordinator_thread_id.clone(),
                    coordinator_name: coordinator_name.clone(),
                    coordinator_model_selection_json: model_selection_json,
                    coordinator_provider_options_json: provider_options_json,
                    worker_routing_json,
                    limits_json,
                    capture_enabled,
                    enabled: true,
                    automation_id,
                    goal,
                    icon,
                    coordinator_icon,
                    coordinator_color,
                    auto_memory_enabled,
                    library_path,
                    library_remote_url,
                    library_push_on_change,
                },
                expected_revision,
            )
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|msg| RpcError::with_code(msg, "CONFLICT"))?;

        let has_documents = !guard
            .list_project_agent_documents(project_id, None)
            .map_err(|e| RpcError::new(e.to_string()))?
            .is_empty();
        if !has_documents {
            seed_project_documents(state, guard, project_id, imported_instructions)?;
        }
        Ok(cfg)
    })?;

    import_coordinator_greeting(
        state,
        &cfg.coordinator_thread_id,
        params.get("userDisplayName").and_then(Value::as_str),
    )?;

    let cfg = if cfg.automation_id.is_none() {
        create_coordinator_heartbeat(state, &cfg, model_selection)?
    } else {
        cfg
    };
    with_db(state, |guard| {
        ensure_project_bot_playbook(state, guard, project_id)
    })?;

    let coordinator_model_changed = existing_cfg
        .as_ref()
        .is_some_and(|c| &c.coordinator_model_selection != model_selection);
    if coordinator_model_changed {
        // Apply the new model to the live coordinator thread; the stored selection
        // diverging from the bound session is what rebinds the next turn.
        let _ = crate::rpc::orchestration::dispatch_command(
            std::sync::Arc::new(state.clone()),
            json!({
                "type": "thread.meta.update",
                "commandId": format!("cmd-{}", Uuid::new_v4()),
                "threadId": coordinator_thread_id,
                "modelSelection": model_selection,
                "createdAt": now_iso(),
            }),
        )
        .await;
    }
    if let Some(automation_id) = cfg.automation_id.as_deref() {
        refresh_coordinator_heartbeat(
            state,
            automation_id,
            coordinator_model_changed.then_some(model_selection),
        )?;
        // A model change runs the heartbeat once so the coordinator picks up the new
        // model right away (TypeScript `configure`); a failed run does not fail configure.
        if coordinator_model_changed
            && cfg.enabled
            && cfg.paused_at.is_none()
            && cfg.archived_at.is_none()
        {
            if let Err(err) = crate::rpc::features::run_automation_now(
                &std::sync::Arc::new(state.clone()),
                automation_id,
            ) {
                tracing::warn!(%project_id, err = %err.message, "coordinator heartbeat run failed");
            }
        }
    }

    let latest = with_db(state, |guard| {
        let latest = guard
            .get_project_agent_config_row(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .ok_or_else(|| RpcError::new("Project Coordinator is not configured."))?;
        let act = guard
            .append_project_agent_activity(
                project_id,
                "config-updated",
                "user",
                None,
                None,
                None,
                None,
                if is_first_configure {
                    "Configured Project Coordinator."
                } else {
                    "Updated Project Coordinator settings."
                },
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(
            state,
            json!({ "type": "activity-appended", "activity": act }),
        );
        Ok(latest)
    })?;
    // Publish the persisted row (with automationId and the real revision).
    publish_event(
        state,
        json!({ "type": "config-upserted", "config": latest.to_contract_json() }),
    );
    let overview = build_overview(state, project_id)?;
    save_receipt(state, request_id, project_id, "configure", &overview);
    Ok(overview)
}

/// Runs `f` with the locked store.
fn with_db<T>(
    state: &AppState,
    f: impl FnOnce(&saint_sqlite::SqliteStore) -> Result<T, RpcError>,
) -> Result<T, RpcError> {
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let guard = db
        .lock()
        .map_err(|_| RpcError::new("Database lock poisoned"))?;
    f(&guard)
}

/// Mirrors a document revision to `<stateDir>/project-context/<projectId>/<logicalPath>`.
fn write_document_mirror(state: &AppState, project_id: &str, logical_path: &str, content: &str) {
    let disk_path = state
        .config
        .state_dir
        .join("project-context")
        .join(project_id)
        .join(logical_path);
    if let Some(parent) = disk_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(error) = std::fs::write(&disk_path, content) {
        tracing::warn!(path = %disk_path.display(), %error, "failed to mirror hub document");
    }
}

/// Documents every new hub starts with (`SEED_DOCUMENTS` in the TypeScript server).
fn seed_documents() -> [(&'static str, &'static str); 9] {
    [
        (
            "overview.md",
            "# Overview\n\nCoordinator is not configured.\n",
        ),
        ("instructions.md", PROJECT_AGENT_SEED_INSTRUCTIONS),
        ("notes.md", "# Notes\n\n"),
        ("decisions.md", "# Decisions\n\n"),
        ("archived.md", "# Archived\n\n"),
        ("artifacts/index.md", "# Artifacts\n\n"),
        (
            playbook::PROJECT_BOT_PLAYBOOK_PATH,
            playbook::PROJECT_BOT_PLAYBOOK,
        ),
        ("internal/manifest.json", "{}\n"),
        (
            "memory/MEMORY.md",
            "# Memory\n\nCurated memory. Threads write their own notes under memory/threads/.\n",
        ),
    ]
}

/// First-configure setup: seed documents, index the hub's threads, and store
/// the initial digest.
fn seed_project_documents(
    state: &AppState,
    guard: &saint_sqlite::SqliteStore,
    project_id: &str,
    imported_instructions: Option<&str>,
) -> Result<(), RpcError> {
    let imported = imported_instructions.filter(|s| !s.trim().is_empty());
    for (path, seed) in seed_documents() {
        let content = match imported {
            Some(text) if path == "instructions.md" => text,
            _ => seed,
        };
        let (_, head) = guard
            .write_project_agent_document(
                project_id,
                path,
                None,
                content,
                "system",
                None,
                &json!([]),
                None,
            )
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|msg| RpcError::with_code(msg, "CONFLICT"))?;
        write_document_mirror(state, project_id, path, content);
        publish_event(
            state,
            json!({ "type": "document-head-updated", "head": head }),
        );
    }
    if imported.is_some() {
        let act = guard
            .append_project_agent_activity(
                project_id,
                "document-written",
                "user",
                None,
                None,
                None,
                Some(&json!({ "path": "instructions.md" })),
                "Imported existing project instructions without overwriting newer server content.",
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(
            state,
            json!({ "type": "activity-appended", "activity": act }),
        );
    }
    let (upserted, summarized, pending) = guard
        .index_project_agent_threads(project_id)
        .map_err(|e| RpcError::new(e.to_string()))?;
    if !upserted.is_empty() {
        publish_event(
            state,
            json!({ "type": "thread-index-upserted", "projectId": project_id, "threads": upserted }),
        );
    }
    let digest = guard
        .save_initial_project_agent_digest(project_id, summarized, pending)
        .map_err(|e| RpcError::new(e.to_string()))?;
    publish_event(
        state,
        json!({ "type": "digest-upserted", "digest": digest }),
    );
    Ok(())
}

/// Creates the hub's project-managed heartbeat automation (project-event
/// schedule, heartbeat mode on the coordinator thread) and links it to the config.
/// Name in the coordinator greeting: the given display name, else the home folder's name
/// (TypeScript `coordinatorWelcomeDisplayName`).
fn coordinator_welcome_display_name(
    user_display_name: Option<&str>,
    home_dir: &std::path::Path,
) -> String {
    if let Some(name) = user_display_name.map(str::trim).filter(|s| !s.is_empty()) {
        return name.to_string();
    }
    let home = home_dir.to_string_lossy();
    home.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("there")
        .to_string()
}

fn coordinator_welcome_text(name: &str) -> String {
    format!(
        "Hi {name}, welcome to your new hub. I coordinate the work here: ask for whatever you need, and I'll either answer you directly or start threads to work on things in parallel.\n\nThreads do the work on their own. The Hub panel on the right shows which ones are working, which are done, and which need you. I'll keep an eye on what's running and post updates when something finishes or needs you. You can also ask me to change my instructions, add repositories, or send you scheduled updates."
    )
}

/// Deterministic greeting id: SHA-1 of `<threadId>:welcome` shaped as a version-5 UUID
/// (TypeScript `coordinatorWelcomeMessageId`), so a reconfigure never greets twice.
fn coordinator_welcome_message_id(thread_id: &str) -> String {
    use sha1::Digest as _;
    let mut hash = sha1::Sha1::digest(format!("{thread_id}:welcome").as_bytes());
    hash[6] = (hash[6] & 0x0f) | 0x50;
    hash[8] = (hash[8] & 0x3f) | 0x80;
    let hex = hex::encode(&hash[..16]);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Writes the assistant welcome into the coordinator thread once, with the
/// `thread.message-sent` event the TypeScript `thread.messages.import` command records.
fn import_coordinator_greeting(
    state: &AppState,
    thread_id: &str,
    user_display_name: Option<&str>,
) -> Result<(), RpcError> {
    let message_id = coordinator_welcome_message_id(thread_id);
    let name = coordinator_welcome_display_name(user_display_name, &state.config.home_dir);
    let text = coordinator_welcome_text(&name);
    let now = now_iso();
    let command_id = format!("project-agent-greeting-{}", Uuid::new_v4());
    let payload = json!({
        "threadId": thread_id,
        "messageId": message_id,
        "role": "assistant",
        "text": text,
        "turnId": Value::Null,
        "streaming": false,
        "source": "native",
        "createdAt": now,
        "updatedAt": now,
    });
    let event_id = Uuid::new_v4().to_string();
    let sequence = with_db(state, |guard| {
        let already = guard
            .list_thread_messages_json(thread_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .iter()
            .any(|m| m["id"].as_str() == Some(message_id.as_str()));
        if already {
            return Ok(None);
        }
        guard
            .upsert_thread_message_full(
                thread_id,
                &message_id,
                None,
                "assistant",
                &text,
                false,
                None,
                None,
                None,
                "native",
                None,
                None,
                &now,
                &now,
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        let mut event = saint_sqlite::NewOrchestrationEvent {
            event_id: event_id.clone(),
            aggregate_kind: "thread".to_string(),
            stream_id: thread_id.to_string(),
            stream_version: 1,
            event_type: "thread.message-sent".to_string(),
            occurred_at: now.clone(),
            command_id: Some(command_id.clone()),
            causation_event_id: None,
            correlation_id: Some(command_id.clone()),
            actor_kind: "server".to_string(),
            payload_json: payload.to_string(),
            metadata_json: "{}".to_string(),
        };
        let (sequence, _) = guard
            .append_orchestration_event_auto(&mut event)
            .map_err(|e| RpcError::new(e.to_string()))?;
        Ok(Some(sequence))
    })?;
    let Some(sequence) = sequence else {
        return Ok(());
    };
    state
        .event_seq
        .fetch_max(sequence, std::sync::atomic::Ordering::SeqCst);
    let _ = state.events.orchestration.send(json!({
        "sequence": sequence,
        "eventId": event_id,
        "aggregateKind": "thread",
        "aggregateId": thread_id,
        "type": "thread.message-sent",
        "occurredAt": now,
        "commandId": command_id,
        "causationEventId": Value::Null,
        "correlationId": command_id,
        "metadata": {},
        "payload": payload,
    }));
    Ok(())
}

fn create_coordinator_heartbeat(
    state: &AppState,
    cfg: &saint_sqlite::repo_project_agent::ProjectAgentConfigRow,
    model_selection: &Value,
) -> Result<saint_sqlite::repo_project_agent::ProjectAgentConfigRow, RpcError> {
    with_db(state, |guard| {
        let definition = guard
            .create_automation_full(&AutomationCreateParams {
                automation_id: format!("automation:{}", Uuid::new_v4()),
                project_id: cfg.project_id.clone(),
                source_thread_id: Some(cfg.coordinator_thread_id.clone()),
                name: format!("{} events", cfg.coordinator_name),
                prompt: playbook::PROJECT_BOT_HEARTBEAT_PROMPT.to_string(),
                schedule_json: json!({ "type": "project-event", "projectId": cfg.project_id })
                    .to_string(),
                enabled: true,
                next_run_at: None,
                model_selection_json: model_selection.to_string(),
                provider_options_json: None,
                runtime_mode: "approval-required".to_string(),
                interaction_mode: "default".to_string(),
                worktree_mode: "auto".to_string(),
                mode: "heartbeat".to_string(),
                target_thread_id: Some(cfg.coordinator_thread_id.clone()),
                proposal_state: None,
                notification_policy: "all".to_string(),
                heartbeat_cooldown_seconds: 60,
                max_iterations: None,
                stop_after_consecutive_failures: Some(3),
                completion_policy_json: r#"{"type":"none"}"#.to_string(),
                minimum_interval_seconds: 60,
                max_runtime_seconds: Some(3600),
                retry_policy_json: r#"{"type":"none"}"#.to_string(),
                misfire_policy: "coalesce".to_string(),
                acknowledged_risks_json: "[]".to_string(),
                managed_by_project: true,
            })
            .map_err(|e| {
                RpcError::new(format!("Failed to create project-event automation: {e}"))
            })?;
        let _ = state.events.automations.send(json!({
            "type": "definition-upserted",
            "definition": definition,
        }));
        let automation_id = definition["id"].as_str().unwrap_or_default();
        guard
            .set_project_agent_automation_id(&cfg.project_id, automation_id, cfg.revision)
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|msg| RpcError::with_code(msg, "CONFLICT"))
    })
}

/// Keeps the heartbeat automation on the current prompt and, when the
/// coordinator model changed, on the new model.
fn refresh_coordinator_heartbeat(
    state: &AppState,
    automation_id: &str,
    model_selection: Option<&Value>,
) -> Result<(), RpcError> {
    with_db(state, |guard| {
        let Some(current) = guard
            .get_automation_json(automation_id)
            .map_err(|e| RpcError::new(e.to_string()))?
        else {
            return Ok(());
        };
        let prompt_stale =
            current["prompt"].as_str() != Some(playbook::PROJECT_BOT_HEARTBEAT_PROMPT);
        let model_stale = model_selection.is_some_and(|ms| &current["modelSelection"] != ms);
        if !prompt_stale && !model_stale {
            return Ok(());
        }
        let update = AutomationUpdateParams {
            prompt: prompt_stale.then(|| playbook::PROJECT_BOT_HEARTBEAT_PROMPT.to_string()),
            model_selection_json: model_selection
                .filter(|_| model_stale)
                .map(Value::to_string),
            ..AutomationUpdateParams::default()
        };
        if let Some(updated) = guard
            .update_automation_full(automation_id, &update)
            .map_err(|e| RpcError::new(format!("Failed to refresh project heartbeat: {e}")))?
        {
            let _ = state.events.automations.send(json!({
                "type": "definition-upserted",
                "definition": updated,
            }));
        }
        Ok(())
    })
}

/// Seeds the coordinator playbook, or refreshes a system-authored copy that
/// drifted from the bundled text; a user-edited playbook is left alone.
fn ensure_project_bot_playbook(
    state: &AppState,
    guard: &saint_sqlite::SqliteStore,
    project_id: &str,
) -> Result<(), RpcError> {
    let path = playbook::PROJECT_BOT_PLAYBOOK_PATH;
    let existing = guard
        .read_project_agent_document(project_id, path, None)
        .map_err(|e| RpcError::new(e.to_string()))?;
    let expected = match &existing {
        None => None,
        Some(doc) => {
            let document = &doc["document"];
            if document["content"].as_str() == Some(playbook::PROJECT_BOT_PLAYBOOK)
                || document["authorKind"].as_str() != Some("system")
            {
                return Ok(());
            }
            document["revision"].as_i64()
        }
    };
    let (_, head) = guard
        .write_project_agent_document(
            project_id,
            path,
            expected,
            playbook::PROJECT_BOT_PLAYBOOK,
            "system",
            None,
            &json!([]),
            None,
        )
        .map_err(|e| RpcError::new(e.to_string()))?
        .map_err(|msg| RpcError::with_code(msg, "CONFLICT"))?;
    write_document_mirror(state, project_id, path, playbook::PROJECT_BOT_PLAYBOOK);
    publish_event(
        state,
        json!({ "type": "document-head-updated", "head": head }),
    );
    Ok(())
}

/// Instruction files Saint writes into a hub's workspace folder (TypeScript
/// `groupWorkspaceScaffold.ts`).
pub(crate) const GROUP_WORKSPACE_INSTRUCTIONS: &str = "# Hub workspace

This folder is the coordinator's scratch space for this Saint Hub.

The hub's instructions live in Saint Hub settings (Memory → Instructions).
Do not treat this folder as the source of those instructions.

Keep working files here. Do not create Studio-style Inbox/Context/Logs/Skills/Outbox
directories — those belong to Studio, not Hubs.
";

const GROUP_WORKSPACE_INSTRUCTION_FILES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

/// Writes the hub instruction files that are missing; an existing file is never replaced.
pub(crate) fn ensure_group_workspace_instructions(workspace_root: &std::path::Path) {
    write_missing_instructions(workspace_root, GROUP_WORKSPACE_INSTRUCTIONS);
}

pub(crate) fn write_missing_instructions(workspace_root: &std::path::Path, text: &str) {
    for name in GROUP_WORKSPACE_INSTRUCTION_FILES {
        let path = workspace_root.join(name);
        if let Ok(mut file) = std::fs::File::create_new(path) {
            use std::io::Write;
            let _ = file.write_all(text.as_bytes());
        }
    }
}

/// Removes a deleted hub's workspace folder only when everything left inside is what Saint
/// generated (the instruction files, unedited) or `.DS_Store`. Only a direct child of the
/// Groups root is ever removed, symlinks are never followed, and errors leave the folder.
/// Returns the folder when it was kept because it holds other files.
fn cleanup_group_workspace_root(
    workspace_root: &std::path::Path,
    groups_root: &std::path::Path,
) -> Option<PathBuf> {
    let parent = workspace_root.parent()?;
    let same = |a: &std::path::Path, b: &std::path::Path| {
        let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
        canon(a) == canon(b)
    };
    if !same(parent, groups_root) {
        return None;
    }
    let meta = std::fs::symlink_metadata(workspace_root).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return None;
    }
    for entry in std::fs::read_dir(workspace_root).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".DS_Store" {
            continue;
        }
        let generated = GROUP_WORKSPACE_INSTRUCTION_FILES.contains(&name.as_str())
            && entry.file_type().is_ok_and(|t| t.is_file())
            && std::fs::read_to_string(entry.path())
                .is_ok_and(|text| text == GROUP_WORKSPACE_INSTRUCTIONS);
        if !generated {
            return Some(workspace_root.to_path_buf());
        }
    }
    let _ = std::fs::remove_dir_all(workspace_root);
    None
}

/// Where a deleted hub's managed library goes: `SAINT_TRASH_DIR`, else the user's trash on
/// macOS and Linux. Windows has no plain trash folder, so the library stays on disk there and
/// its path goes back to the client.
fn library_trash_dir(home: &std::path::Path) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("SAINT_TRASH_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    if cfg!(target_os = "macos") {
        Some(home.join(".Trash"))
    } else if cfg!(windows) {
        None
    } else {
        Some(
            home.join(".local")
                .join("share")
                .join("Trash")
                .join("files"),
        )
    }
}

/// Moves the library into the trash under a unique name. Never deletes it.
fn move_library_to_trash(root: &std::path::Path, home: &std::path::Path) -> bool {
    let Some(trash) = library_trash_dir(home) else {
        return false;
    };
    if std::fs::create_dir_all(&trash).is_err() {
        return false;
    }
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "library".to_string());
    let suffix: String = Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(8)
        .collect();
    std::fs::rename(root, trash.join(format!("{name}-{suffix}"))).is_ok()
}

/// TypeScript `deleteGroup`: the hub's own threads and project go through orchestration
/// (stopping at the first refusal while the hub is still intact), then its automations,
/// coordinator rows and context mirror. A managed library moves to the trash, a custom one
/// is never touched, and the workspace folder goes only when Saint wrote all of it.
async fn handle_delete(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    let confirm_name = req_str(&params, "confirmName")?;
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    let project = require_project_exists(state, project_id)?;
    let expected_title = project["title"].as_str().unwrap_or("").trim();
    if confirm_name != expected_title {
        return Err(RpcError::with_code(
            "Type the hub's name exactly to confirm deletion.",
            "FORBIDDEN",
        ));
    }
    let require_empty = params
        .get("requireEmpty")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_group = project["kind"].as_str() == Some("group");

    let root_lock = state.library_locks.project_root_lock(project_id).await;
    let _root_guard = root_lock.lock().await;

    let (custom_lib, lib_root, thread_ids) = with_db(state, |db| {
        let cfg = db
            .get_project_agent_config_row(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?;
        let coordinator = cfg.as_ref().map(|c| c.coordinator_thread_id.clone());
        let threads = db
            .list_project_agent_group_threads(project_id, coordinator.as_deref())
            .map_err(|e| RpcError::new(e.to_string()))?;
        let custom_lib = cfg.as_ref().and_then(|c| c.library_path.clone());
        let lib_root =
            lib::resolve_library_root(&state.config.state_dir, project_id, custom_lib.as_deref())?;
        if custom_lib.is_none() {
            lib::assert_library_root_location(
                &lib_root,
                &state.config.state_dir,
                &state.config.groups_workspace_root,
                &state.config.studio_workspace_root,
                false,
                project_id,
            )?;
        }
        if require_empty {
            // The dialog's "still empty" probe is only a hint: check again under the lock.
            let index_pristine = db
                .list_project_agent_thread_index(project_id)
                .map_err(|e| RpcError::new(e.to_string()))?
                .iter()
                .all(|e| e["threadId"].as_str() == coordinator.as_deref());
            let (tasks, _) = db
                .list_project_agent_tasks(project_id, None, None, 1, true)
                .map_err(|e| RpcError::new(e.to_string()))?;
            let seeds = seed_documents();
            let documents_pristine = db
                .list_project_agent_documents(project_id, None)
                .map_err(|e| RpcError::new(e.to_string()))?
                .iter()
                .all(|head| {
                    seeds.iter().any(|(path, content)| {
                        head["logicalPath"].as_str() == Some(path)
                            && head["contentHash"].as_str()
                                == Some(content_sha256(content).as_str())
                    })
                });
            if !index_pristine
                || !tasks.is_empty()
                || !threads.is_empty()
                || !documents_pristine
                || !library_is_empty(&lib_root)?
            {
                return Err(RpcError::with_code(
                    "This hub is no longer empty — finish setup or delete it from the hub's settings.",
                    "CONFLICT",
                ));
            }
        }
        // Only threads living in the hub project are deleted; linked-repo workers are
        // detached and keep running.
        let thread_ids: Vec<String> = coordinator
            .into_iter()
            .chain(
                threads
                    .into_iter()
                    .filter(|t| t.project_id == project_id)
                    .map(|t| t.thread_id),
            )
            .collect();
        Ok((custom_lib, lib_root, thread_ids))
    })?;

    let shared = std::sync::Arc::new(state.clone());
    for thread_id in thread_ids {
        crate::rpc::orchestration::dispatch_command(
            shared.clone(),
            json!({
                "type": "thread.delete",
                "commandId": Uuid::new_v4().to_string(),
                "threadId": thread_id,
                "createdAt": now_iso(),
            }),
        )
        .await
        .map_err(|e| {
            RpcError::with_code(
                format!("Failed to delete hub threads: {}", e.message),
                "CONFLICT",
            )
        })?;
    }
    if is_group {
        crate::rpc::orchestration::dispatch_command(
            shared.clone(),
            json!({
                "type": "project.delete",
                "commandId": Uuid::new_v4().to_string(),
                "projectId": project_id,
                "createdAt": now_iso(),
            }),
        )
        .await
        .map_err(|e| RpcError::new(format!("Failed to delete the hub project: {}", e.message)))?;
    }

    with_db(state, |db| {
        let automations = db
            .list_automations_full(Some(project_id), true)
            .map_err(|e| RpcError::new(e.to_string()))?;
        for definition in automations {
            let Some(id) = definition["id"].as_str() else {
                continue;
            };
            if db.delete_automation(id).is_ok() {
                let _ = state.events.automations.send(json!({
                    "type": "definition-deleted",
                    "automationId": id,
                }));
            }
        }
        db.purge_project_agent_rows(project_id)
            .map_err(|e| RpcError::new(format!("Failed to delete hub coordinator data: {e}")))
    })?;

    state.digest_refreshes.lock().await.remove(project_id);
    let library_left = if custom_lib.is_some() {
        // A user-chosen library folder is never moved or deleted.
        lib_root.exists().then_some(lib_root.clone())
    } else if lib_root.exists() && !move_library_to_trash(&lib_root, &state.config.home_dir) {
        Some(lib_root.clone())
    } else {
        None
    };
    // The context mirror is app-owned state. A managed library that could not be trashed
    // lives inside it and stays.
    let context_root = state
        .config
        .state_dir
        .join("project-context")
        .join(project_id);
    if library_left
        .as_deref()
        .is_some_and(|left| left.starts_with(&context_root))
    {
        if let Ok(entries) = std::fs::read_dir(&context_root) {
            for entry in entries.flatten() {
                if library_left.as_deref() != Some(entry.path().as_path()) {
                    let path = entry.path();
                    let _ = if path.is_dir() {
                        std::fs::remove_dir_all(path)
                    } else {
                        std::fs::remove_file(path)
                    };
                }
            }
        }
    } else {
        let _ = std::fs::remove_dir_all(&context_root);
    }
    let workspace_left = if is_group {
        project["workspaceRoot"].as_str().and_then(|root| {
            cleanup_group_workspace_root(
                std::path::Path::new(root),
                &state.config.groups_workspace_root,
            )
        })
    } else {
        None
    };

    let result = json!({
        "deletedProjectId": project_id,
        "libraryLeftOnDiskPath": library_left.map(|p| p.to_string_lossy().into_owned()),
        "workspaceLeftOnDiskPath": workspace_left.map(|p| p.to_string_lossy().into_owned()),
    });
    save_receipt(state, request_id, project_id, "delete", &result);
    Ok(result)
}

/// Hex SHA-256 of a document, as document heads store it.
fn content_sha256(content: &str) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(content.as_bytes()))
}

/// Whether the library holds anything a user made. A missing root is empty, and so is one
/// whose only entry is the seeded `Artifacts/` scaffold with nothing listed inside.
fn library_is_empty(root: &std::path::Path) -> Result<bool, RpcError> {
    if !root.is_dir() {
        return Ok(true);
    }
    let top = lib::list_library_entries(root, None)?;
    Ok(match top.as_slice() {
        [] => true,
        [only] if only["name"] == "Artifacts" && only["kind"] == "directory" => {
            lib::list_library_entries(root, Some("Artifacts"))?.is_empty()
        }
        _ => false,
    })
}

/// TypeScript `resolveGroupCoordinatorProject`: the project, when it exists and is a hub.
pub(crate) fn require_group_coordinator_project(
    state: &AppState,
    project_id: &str,
) -> Result<Value, RpcError> {
    let project = with_db(state, |guard| {
        guard
            .get_project_json(project_id)
            .map_err(|e| RpcError::new(e.to_string()))
    })?
    .ok_or_else(|| {
        RpcError::with_code(
            format!("Project \"{project_id}\" was not found."),
            "NOT_FOUND",
        )
    })?;
    if project["kind"] != "group" {
        return Err(RpcError::with_code(
            "The coordinator is only available on hubs.",
            "FORBIDDEN",
        ));
    }
    Ok(project)
}

/// TypeScript `linkProjectIntoGroup`: links an ordinary repository to a hub for the user or the
/// hub's coordinator, replaying `request_id`.
pub(crate) fn link_project_into_group(
    state: &AppState,
    request_id: &str,
    project_id: &str,
    linked_project_id: &str,
    actor_kind: &str,
    actor_thread_id: Option<&str>,
) -> Result<Value, RpcError> {
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    require_group_coordinator_project(state, project_id)?;
    if linked_project_id == project_id {
        return Err(RpcError::with_code(
            "A hub cannot link to itself.",
            "INVALID_INPUT",
        ));
    }
    let linked = with_db(state, |guard| {
        guard
            .get_project_json(linked_project_id)
            .map_err(|e| RpcError::new(e.to_string()))
    })?
    .ok_or_else(|| {
        RpcError::with_code(
            format!("Project \"{linked_project_id}\" was not found."),
            "NOT_FOUND",
        )
    })?;
    if !crate::agent_gateway::is_ordinary_project(state, &linked) {
        return Err(RpcError::with_code(
            "Only ordinary repositories can be linked to a hub.",
            "FORBIDDEN",
        ));
    }
    let title = linked["title"].as_str().unwrap_or(linked_project_id);
    with_db(state, |guard| {
        if let Some(activity) = guard
            .update_project_agent_link_as(
                project_id,
                linked_project_id,
                true,
                title,
                actor_kind,
                actor_thread_id,
            )
            .map_err(|e| RpcError::new(e.to_string()))?
        {
            publish_event(
                state,
                json!({"type":"activity-appended","activity":activity}),
            );
        }
        // Linking is a project-level relation, so it succeeds before the hub is configured;
        // only the config publish waits for one.
        if let Some(cfg) = guard
            .get_project_agent_config_row(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?
        {
            publish_event(
                state,
                json!({ "type": "config-upserted", "config": cfg.to_contract_json() }),
            );
        }
        Ok(())
    })?;
    let overview = build_overview(state, project_id)?;
    save_receipt(state, request_id, project_id, "linkProject", &overview);
    Ok(overview)
}

fn handle_link_project(state: &AppState, params: Value, link: bool) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    let linked_project_id = req_str(&params, "linkedProjectId")?;
    if link {
        return link_project_into_group(
            state,
            request_id,
            project_id,
            linked_project_id,
            "user",
            None,
        );
    }
    if project_id == linked_project_id {
        return Err(RpcError::with_code(
            "A project cannot link to itself.",
            "INVALID_INPUT",
        ));
    }
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    let _ = require_project_exists(state, project_id)?;

    {
        let db = state
            .db
            .as_ref()
            .ok_or_else(|| RpcError::new("Database unavailable"))?;
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        let linked = guard
            .get_project_json(linked_project_id)
            .map_err(|e| RpcError::new(e.to_string()))?;
        if link && linked.is_none() {
            return Err(RpcError::with_code(
                format!("Project '{linked_project_id}' was not found."),
                "NOT_FOUND",
            ));
        }
        let title = linked
            .as_ref()
            .and_then(|p| p["title"].as_str())
            .unwrap_or(linked_project_id);
        if let Some(activity) = guard
            .update_project_agent_link(project_id, linked_project_id, link, title)
            .map_err(|e| RpcError::new(e.to_string()))?
        {
            publish_event(
                state,
                json!({"type":"activity-appended","activity":activity}),
            );
        }
        if let Some(cfg) = guard
            .get_project_agent_config_row(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?
        {
            publish_event(
                state,
                json!({ "type": "config-upserted", "config": cfg.to_contract_json() }),
            );
        }
    }
    let overview = build_overview(state, project_id)?;
    save_receipt(
        state,
        request_id,
        project_id,
        if link { "linkProject" } else { "unlinkProject" },
        &overview,
    );
    Ok(overview)
}

/// A hub lifecycle action (TypeScript `pauseGroup`, `resumeGroup`, `archiveGroup`,
/// `unarchiveGroup`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HubLifecycle {
    Pause,
    Resume,
    Archive,
    Unarchive,
}

impl HubLifecycle {
    fn receipt(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Archive => "archive",
            Self::Unarchive => "unarchive",
        }
    }

    fn summary(self) -> &'static str {
        match self {
            Self::Pause => "Paused hub.",
            Self::Resume => "Resumed hub.",
            Self::Archive => "Archived hub.",
            Self::Unarchive => "Unarchived hub.",
        }
    }
}

/// Pause and archive turn the hub's automations off and record exactly which were on, so
/// resume and unarchive restore only those; a hub still paused keeps them off when it is
/// unarchived. Pause interrupts live turns, archive and unarchive move the hub's own threads
/// (linked-repo workers stay untouched). Repeating an action changes nothing.
async fn handle_lifecycle(
    state: &AppState,
    params: Value,
    action: HubLifecycle,
) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    let commands = with_db(state, |db| {
        let cfg = db
            .get_project_agent_config_row(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .ok_or_else(|| {
                RpcError::with_code("Project coordinator is not configured.", "NOT_FOUND")
            })?;
        let paused = cfg.paused_at.is_some();
        let archived = cfg.archived_at.is_some();
        let applies = match action {
            HubLifecycle::Pause => !paused,
            HubLifecycle::Resume => paused,
            HubLifecycle::Archive => !archived,
            HubLifecycle::Unarchive => archived,
        };
        if !applies {
            return Ok(None);
        }
        let now = now_iso();
        let mut ids = cfg.paused_automation_ids.clone().unwrap_or_default();
        let restore = |ids: &mut Vec<String>| {
            for id in ids.drain(..) {
                // The hub itself is open again either way; the automation can be turned on by hand.
                if let Err(err) = crate::rpc::features::set_automation_enabled(state, db, &id, true)
                {
                    tracing::warn!("Automation {id} stayed paused: {}", err.message);
                }
            }
        };
        let (paused_at, archived_at) = match action {
            HubLifecycle::Pause | HubLifecycle::Archive => {
                let enabled = db
                    .list_enabled_project_automation_ids(project_id)
                    .map_err(|e| RpcError::new(e.to_string()))?;
                for id in enabled {
                    if let Err(err) =
                        crate::rpc::features::set_automation_enabled(state, db, &id, false)
                    {
                        // Nothing records the ones already turned off, so give them back.
                        restore(&mut ids);
                        return Err(err);
                    }
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
                if action == HubLifecycle::Pause {
                    (Some(now.clone()), cfg.archived_at.clone())
                } else {
                    (cfg.paused_at.clone(), Some(now.clone()))
                }
            }
            HubLifecycle::Resume => {
                restore(&mut ids);
                (None, cfg.archived_at.clone())
            }
            HubLifecycle::Unarchive => {
                if !paused {
                    restore(&mut ids);
                }
                (cfg.paused_at.clone(), None)
            }
        };
        let saved = db
            .save_project_agent_lifecycle(
                project_id,
                paused_at.as_deref(),
                archived_at.as_deref(),
                &ids,
            )
            .map_err(|e| RpcError::new(e.to_string()))?
            .ok_or_else(|| {
                RpcError::with_code("Project coordinator is not configured.", "NOT_FOUND")
            })?;
        publish_event(
            state,
            json!({ "type": "config-upserted", "config": saved.to_contract_json() }),
        );
        let coordinator = cfg.coordinator_thread_id.as_str();
        let threads = db
            .list_project_agent_group_threads(project_id, Some(coordinator))
            .map_err(|e| RpcError::new(e.to_string()))?;
        let (command, mut targets) = match action {
            HubLifecycle::Pause => {
                let coordinator_live = db
                    .thread_latest_turn_running(coordinator)
                    .map_err(|e| RpcError::new(e.to_string()))?;
                let mut targets: Vec<String> = Vec::new();
                if coordinator_live {
                    targets.push(coordinator.to_string());
                }
                ("thread.turn.interrupt", targets)
            }
            HubLifecycle::Resume => ("", Vec::new()),
            HubLifecycle::Archive => ("thread.archive", vec![coordinator.to_string()]),
            HubLifecycle::Unarchive => ("thread.unarchive", vec![coordinator.to_string()]),
        };
        targets.extend(
            threads
                .into_iter()
                .filter(|t| match action {
                    HubLifecycle::Pause => t.live,
                    HubLifecycle::Resume => false,
                    HubLifecycle::Archive => t.project_id == project_id && !t.archived,
                    HubLifecycle::Unarchive => t.project_id == project_id && t.archived,
                })
                .map(|t| t.thread_id),
        );
        Ok(Some((command, targets)))
    })?;
    if let Some((command, targets)) = commands {
        // A failed command must not undo the lifecycle change (TypeScript ignores them too).
        let shared = std::sync::Arc::new(state.clone());
        for thread_id in targets {
            let _ = crate::rpc::orchestration::dispatch_command(
                shared.clone(),
                json!({
                    "type": command,
                    "commandId": Uuid::new_v4().to_string(),
                    "threadId": thread_id,
                    "createdAt": now_iso(),
                }),
            )
            .await;
        }
        with_db(state, |db| {
            let activity = db
                .append_project_agent_activity(
                    project_id,
                    "config-updated",
                    "user",
                    None,
                    None,
                    None,
                    None,
                    action.summary(),
                )
                .map_err(|e| RpcError::new(e.to_string()))?;
            publish_event(
                state,
                json!({ "type": "activity-appended", "activity": activity }),
            );
            Ok(())
        })?;
    }
    let overview = build_overview(state, project_id)?;
    save_receipt(state, request_id, project_id, action.receipt(), &overview);
    // Events recorded while the hub was paused are still queued; a fresh wake pass re-drives
    // them now that the gate is open (TypeScript `processPendingWakes`). A hub unarchived
    // while still paused stays quiet.
    let unpaused = overview
        .pointer("/config/pausedAt")
        .map_or(true, Value::is_null);
    if action == HubLifecycle::Resume || (action == HubLifecycle::Unarchive && unpaused) {
        wake::spawn_process_pending_wakes(state, project_id);
    }
    Ok(overview)
}

/// TypeScript `restartCoordinator`: stops the coordinator's provider session and runs its
/// heartbeat now, on the same thread, so the conversation carries on. A paused or archived
/// hub must be reopened first.
async fn handle_restart_coordinator(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    let cfg = with_db(state, |db| {
        db.get_project_agent_config_row(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .ok_or_else(|| {
                RpcError::with_code("Project coordinator is not configured.", "NOT_FOUND")
            })
    })?;
    if cfg.paused_at.is_some() || cfg.archived_at.is_some() {
        return Err(RpcError::with_code(
            "Resume or unarchive the hub before restarting its coordinator.",
            "CONFLICT",
        ));
    }
    let shared = std::sync::Arc::new(state.clone());
    crate::rpc::orchestration::dispatch_command(
        shared.clone(),
        json!({
            "type": "thread.session.stop",
            "commandId": Uuid::new_v4().to_string(),
            "threadId": cfg.coordinator_thread_id,
            "createdAt": now_iso(),
        }),
    )
    .await?;
    if let Some(automation_id) = cfg.automation_id.as_deref().filter(|_| cfg.enabled) {
        crate::rpc::features::run_automation_now(&shared, automation_id).map_err(|e| {
            RpcError::new(format!("Failed to restart the coordinator: {}", e.message))
        })?;
    }
    with_db(state, |db| {
        let activity = db
            .append_project_agent_activity(
                project_id,
                "config-updated",
                "user",
                None,
                None,
                None,
                None,
                "Restarted coordinator.",
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(
            state,
            json!({ "type": "activity-appended", "activity": activity }),
        );
        Ok(())
    })?;
    let overview = build_overview(state, project_id)?;
    save_receipt(
        state,
        request_id,
        project_id,
        "restartCoordinator",
        &overview,
    );
    Ok(overview)
}

fn handle_start_goal(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    let objective = req_str(&params, "objective")?;
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    let acceptance_criteria = opt_str(&params, "acceptanceCriteria");
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let goal = {
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        let cfg = guard
            .get_project_agent_config_row(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .ok_or_else(|| {
                RpcError::with_code("Project coordinator must be configured first.", "NOT_FOUND")
            })?;
        let limits_json = params
            .get("limits")
            .filter(|v| v.is_object())
            .map(Value::to_string)
            .unwrap_or_else(|| cfg.limits.to_string());
        let goal = guard
            .create_project_agent_goal(project_id, objective, acceptance_criteria, &limits_json)
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|msg| RpcError::with_code(msg, "CONFLICT"))?;
        let act = guard
            .append_project_agent_activity(
                project_id,
                "goal-started",
                "user",
                None,
                goal["id"].as_str(),
                None,
                None,
                &format!("Started goal: {objective}"),
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(state, json!({ "type": "goal-upserted", "goal": goal }));
        publish_event(
            state,
            json!({ "type": "activity-appended", "activity": act }),
        );
        goal
    };
    save_receipt(state, request_id, project_id, "startGoal", &goal);
    Ok(goal)
}

fn handle_update_goal(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    let goal_id = req_str(&params, "goalId")?;
    let expected_revision = params
        .get("expectedRevision")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::with_code("expectedRevision is required", "INVALID_INPUT"))?;
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    let objective = opt_str(&params, "objective");
    let acceptance_criteria = match params.get("acceptanceCriteria") {
        Some(Value::String(s)) => Some(Some(s.as_str())),
        Some(Value::Null) => Some(None),
        _ => None,
    };
    let scope_version = params.get("scopeVersion").and_then(Value::as_i64);

    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let goal = {
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        let goal = guard
            .update_project_agent_goal(
                project_id,
                goal_id,
                expected_revision,
                objective,
                acceptance_criteria,
                scope_version,
                None,
            )
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|msg| RpcError::with_code(msg, "CONFLICT"))?;
        let act = guard
            .append_project_agent_activity(
                project_id,
                "goal-updated",
                "user",
                None,
                Some(goal_id),
                None,
                None,
                "Updated authorized goal scope.",
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(state, json!({ "type": "goal-upserted", "goal": goal }));
        publish_event(
            state,
            json!({ "type": "activity-appended", "activity": act }),
        );
        goal
    };
    save_receipt(state, request_id, project_id, "updateGoal", &goal);
    Ok(goal)
}

async fn handle_goal_status(
    state: &AppState,
    params: Value,
    status: &str,
    activity_kind: &str,
) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    let goal_id = req_str(&params, "goalId")?;
    let expected_revision = params
        .get("expectedRevision")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::with_code("expectedRevision is required", "INVALID_INPUT"))?;
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    require_hub(state, project_id)?;
    let (goal, targets) = with_db(state, |guard| {
        let current = guard
            .get_project_agent_goal(project_id, goal_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .ok_or_else(|| RpcError::with_code("Project goal was not found.", "NOT_FOUND"))?;
        if current["status"] == "stopped" && status != "stopped" {
            return Err(RpcError::with_code(
                "A stopped goal cannot be reopened.",
                "INVALID_INPUT",
            ));
        }
        let mut targets = std::collections::BTreeSet::new();
        if status == "stopped" && current["status"] != "stopped" {
            if let Some(cfg) = guard
                .get_project_agent_config_row(project_id)
                .map_err(|e| RpcError::new(e.to_string()))?
            {
                targets.insert(cfg.coordinator_thread_id);
            }
            let mut cursor = None;
            loop {
                let (tasks, next) = guard
                    .list_project_agent_tasks(
                        project_id,
                        Some(goal_id),
                        cursor.as_deref(),
                        100,
                        false,
                    )
                    .map_err(|e| RpcError::new(e.to_string()))?;
                for task in tasks {
                    if !matches!(task["status"].as_str(), Some("done" | "cancelled")) {
                        if let Some(id) = task["assignedThreadId"].as_str() {
                            targets.insert(id.to_owned());
                        }
                    }
                }
                cursor = next;
                if cursor.is_none() {
                    break;
                }
            }
        }
        let goal = guard
            .update_project_agent_goal(
                project_id,
                goal_id,
                expected_revision,
                None,
                None,
                None,
                Some(status),
            )
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|msg| RpcError::with_code(msg, "CONFLICT"))?;
        let act = guard
            .append_project_agent_activity(
                project_id,
                activity_kind,
                "user",
                None,
                Some(goal_id),
                None,
                None,
                match status {
                    "paused" => "Paused the project goal. Current tasks may settle.",
                    "stopped" => "Stopped the project goal. Pending continuations were cancelled.",
                    _ => "Resumed the project goal.",
                },
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(state, json!({ "type": "goal-upserted", "goal": goal }));
        publish_event(
            state,
            json!({ "type": "activity-appended", "activity": act }),
        );
        Ok((goal, targets))
    })?;
    if !targets.is_empty() {
        let shared = std::sync::Arc::new(state.clone());
        for thread_id in targets {
            // Dispatching an interrupt for an idle thread would fabricate an interrupted session.
            if state.turn_runtime.has_active_turn(&thread_id).await
                || state.turn_runtime.has_queued_turns(&thread_id).await
                || state
                    .active_turn_cancels
                    .lock()
                    .await
                    .contains_key(&thread_id)
            {
                crate::rpc::orchestration::dispatch_command(
                    shared.clone(),
                    json!({
                        "type":"thread.turn.interrupt", "threadId":thread_id,
                        "commandId":Uuid::new_v4().to_string(), "createdAt":now_iso()
                    }),
                )
                .await?;
            }
        }
    }
    save_receipt(state, request_id, project_id, activity_kind, &goal);
    Ok(goal)
}

fn handle_create_task(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    let goal_id = req_str(&params, "goalId")?;
    let title = req_str(&params, "title")?;
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    let description = opt_str(&params, "description");
    let acceptance_criteria = opt_str(&params, "acceptanceCriteria");
    let deps: Vec<String> = params
        .get("dependsOnTaskIds")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let task = {
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        let task = guard
            .create_project_agent_task(
                project_id,
                goal_id,
                title,
                description,
                acceptance_criteria,
                &deps,
            )
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|msg| RpcError::with_code(msg, "INVALID_INPUT"))?;
        let act = guard
            .append_project_agent_activity(
                project_id,
                "task-created",
                "user",
                None,
                Some(goal_id),
                task["id"].as_str(),
                None,
                &format!("Created task: {title}"),
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(state, json!({ "type": "task-upserted", "task": task }));
        publish_event(
            state,
            json!({ "type": "activity-appended", "activity": act }),
        );
        task
    };
    save_receipt(state, request_id, project_id, "createTask", &task);
    Ok(task)
}

fn handle_update_task(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    let task_id = req_str(&params, "taskId")?;
    let expected_revision = params
        .get("expectedRevision")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::with_code("expectedRevision is required", "INVALID_INPUT"))?;
    let title = opt_str(&params, "title");
    let description = match params.get("description") {
        Some(Value::String(s)) => Some(Some(s.as_str())),
        Some(Value::Null) => Some(None),
        _ => None,
    };
    let acceptance_criteria = match params.get("acceptanceCriteria") {
        Some(Value::String(s)) => Some(Some(s.as_str())),
        Some(Value::Null) => Some(None),
        _ => None,
    };
    let status = opt_str(&params, "status");
    let deps_vec: Option<Vec<String>> = params
        .get("dependsOnTaskIds")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        });
    let archived = params.get("archived").and_then(Value::as_bool);
    let accept = params.get("accept").and_then(Value::as_bool);

    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let task = {
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        let tx = guard
            .connection()
            .unchecked_transaction()
            .map_err(|e| RpcError::new(e.to_string()))?;
        if let Some((operation, prev)) = guard
            .get_project_agent_receipt(request_id)
            .map_err(|e| RpcError::new(e.to_string()))?
        {
            if operation != "updateTask" || prev["projectId"] != project_id || prev["id"] != task_id
            {
                return Err(RpcError::with_code(
                    "Request ID already used for another operation or task.",
                    "CONFLICT",
                ));
            }
            return Ok(prev);
        }
        let task = guard
            .update_project_agent_task(
                project_id,
                task_id,
                expected_revision,
                title,
                description,
                acceptance_criteria,
                status,
                deps_vec.as_deref(),
                archived,
                accept,
            )
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|msg| RpcError::with_code(msg, "CONFLICT"))?;
        let act_kind = if accept == Some(true) {
            "task-accepted"
        } else {
            "task-updated"
        };
        let act = guard
            .append_project_agent_activity(
                project_id,
                act_kind,
                "user",
                None,
                task["goalId"].as_str(),
                Some(task_id),
                None,
                &format!(
                    "Updated task: {}",
                    task["title"].as_str().unwrap_or(task_id)
                ),
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        guard
            .put_project_agent_receipt(request_id, project_id, "updateTask", &task)
            .map_err(|e| RpcError::new(e.to_string()))?;
        tx.commit().map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(state, json!({ "type": "task-upserted", "task": task }));
        publish_event(
            state,
            json!({ "type": "activity-appended", "activity": act }),
        );
        task
    };
    Ok(task)
}

fn handle_write_document(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    let logical_path = req_str(&params, "logicalPath")?;
    let content = params
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::with_code("content is required", "INVALID_INPUT"))?;
    if content.len() > 256 * 1024 {
        return Err(RpcError::with_code(
            "Document content exceeds 256 KiB limit.",
            "INVALID_INPUT",
        ));
    }
    let sources = params.get("sources").cloned().unwrap_or_else(|| json!([]));
    crate::project_agent_documents::write_document(
        state,
        &crate::project_agent_documents::Actor::USER,
        &crate::project_agent_documents::WriteDocument {
            request_id,
            project_id,
            logical_path,
            expected_revision: params.get("expectedRevision").and_then(Value::as_i64),
            content,
            sources: &sources,
            import_external: params.get("importExternal") == Some(&Value::Bool(true)),
        },
    )
}

fn handle_export_documents(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    let dest_dir_raw = req_str(&params, "destinationDirectory")?;
    let logical_paths: Vec<String> = params
        .get("logicalPaths")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::with_code("logicalPaths array is required", "INVALID_INPUT"))?
        .iter()
        .filter_map(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    let dest_root = PathBuf::from(dest_dir_raw);
    if !dest_root.is_absolute() {
        return Err(RpcError::with_code(
            "destinationDirectory must be an absolute path.",
            "INVALID_INPUT",
        ));
    }
    std::fs::create_dir_all(&dest_root)
        .map_err(|e| RpcError::new(format!("Could not create destinationDirectory: {e}")))?;

    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let mut exported_paths = Vec::new();
    {
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        for raw_lp in &logical_paths {
            let lp = lib::normalize_library_relative_path(raw_lp)?;
            let doc_res = guard
                .read_project_agent_document(project_id, &lp, None)
                .map_err(|e| RpcError::new(e.to_string()))?
                .ok_or_else(|| {
                    RpcError::with_code(format!("Document '{lp}' was not found."), "NOT_FOUND")
                })?;
            let content = doc_res["document"]["content"].as_str().unwrap_or("");
            let out_path = dest_root.join(&lp);
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    RpcError::new(format!("Failed creating export parent dir: {e}"))
                })?;
            }
            std::fs::write(&out_path, content)
                .map_err(|e| RpcError::new(format!("Failed writing exported document: {e}")))?;
            exported_paths.push(out_path.to_string_lossy().into_owned());
        }
    }
    let result = json!({ "exportedPaths": exported_paths });
    save_receipt(state, request_id, project_id, "exportDocuments", &result);
    Ok(result)
}

fn handle_exclude_thread(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    let thread_id = req_str(&params, "threadId")?;
    let excluded = params
        .get("excluded")
        .and_then(Value::as_bool)
        .ok_or_else(|| RpcError::with_code("excluded boolean is required", "INVALID_INPUT"))?;
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let entry = {
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        let summary_status = if excluded { "skipped" } else { "pending" };
        let entry = guard
            .upsert_project_agent_thread_index(
                project_id,
                thread_id,
                excluded,
                false,
                summary_status,
                Some(&now_iso()),
                None,
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(
            state,
            json!({
                "type": "thread-index-upserted",
                "projectId": project_id,
                "threads": [entry],
            }),
        );
        entry
    };
    save_receipt(state, request_id, project_id, "excludeThread", &entry);
    schedule_digest(state, project_id);
    Ok(entry)
}

type DigestLock = std::sync::Arc<tokio::sync::Mutex<Option<(String, Option<std::time::Instant>)>>>;
pub(crate) type DigestRefreshes = tokio::sync::Mutex<std::collections::HashMap<String, DigestLock>>;

// Only project the fields needed for generation. Activity source metadata and document
// contents must not be forwarded to a provider.
fn digest_input(
    db: &saint_sqlite::SqliteStore,
    id: &str,
) -> Result<Value, saint_sqlite::SqliteStoreError> {
    let (activity, _) = db.list_project_agent_activity(id, None, 40)?;
    let activity: Vec<_> = activity
        .iter()
        .filter(|a| a["kind"] != "wake-skipped")
        .map(|a| json!({"id":a["id"],"sequence":a["sequence"],"summary":a["summary"]}))
        .collect();
    let (tasks, _) = db.list_project_agent_tasks(id, None, None, 100, false)?;
    let tasks: Vec<_> = tasks
        .iter()
        .map(|t| json!({"id":t["id"],"revision":t["revision"],"status":t["status"]}))
        .collect();
    let documents: Vec<_> = db
        .list_project_agent_documents(id, None)?
        .iter()
        .map(|d| json!({"path":d["logicalPath"],"revision":d["revision"],"hash":d["contentHash"]}))
        .collect();
    let mut threads = db.list_project_agent_thread_index(id)?;
    threads.retain(|row| row["excluded"] == false);
    Ok(json!({"activity":activity,"tasks":tasks,"documents":documents,"threads":threads}))
}

fn digest_output(result: Value, data: &Value) -> (String, Vec<Value>) {
    let mut items = Vec::new();
    for (index, item) in result["focusItems"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let Some(source) = item["source"].as_str() else {
            continue;
        };
        let known = |list: &str, key: &str| {
            data[list]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row[key] == source))
        };
        let field = match item["kind"].as_str() {
            Some("task") if known("tasks", "id") => Some("taskId"),
            Some("artifact") if known("documents", "path") => Some("artifactPath"),
            Some("message") if known("threads", "threadId") => Some("sourceThreadId"),
            Some("blocker")
                if known("activity", "id")
                    || known("tasks", "id")
                    || known("documents", "path")
                    || known("threads", "threadId") =>
            {
                None
            }
            _ => continue,
        };
        let id = format!("focus-{index}-{source}");
        let id = if id.encode_utf16().count() > 128 {
            format!("focus-{index}-{}", content_sha256(source))
        } else {
            id
        };
        let mut focus = json!({"id":id,"title":item["title"],"kind":item["kind"],"pinned":false});
        if let Some(field) = field {
            focus[field] = json!(source);
        }
        items.push(focus);
    }
    (
        result["summary"]
            .as_str()
            .expect("validated digest summary")
            .trim()
            .to_owned(),
        items,
    )
}

fn digest_profile_key(settings: &Value) -> String {
    let selection = &settings["textGenerationModelSelection"];
    let (provider, instance) = crate::rpc::text_generation::selected_profile(settings, selection);
    content_sha256(
        &json!([
            selection,
            settings["providerInstances"][instance],
            settings["providers"][provider]
        ])
        .to_string(),
    )
}

/// The per-hub digest lock and its generation cache.
async fn digest_lock(state: &AppState, project_id: &str) -> DigestLock {
    state
        .digest_refreshes
        .lock()
        .await
        .entry(project_id.to_owned())
        .or_default()
        .clone()
}

/// Indexes the hub's threads and regenerates its digest unless its input is unchanged.
/// The caller holds the hub's [`digest_lock`].
async fn regenerate_digest(
    state: &AppState,
    project_id: &str,
    backfill: bool,
    cache: &mut Option<(String, Option<std::time::Instant>)>,
) -> Result<(), RpcError> {
    let settings = crate::rpc::server_and_provider::load_settings(state);
    let selection = &settings["textGenerationModelSelection"];
    let profile_key = digest_profile_key(&settings);
    let db_error = |e: saint_sqlite::SqliteStoreError| RpcError::new(e.to_string());
    let (input, previous, summarized, pending) = with_db(state, |guard| {
        let mut upserted = if backfill {
            guard
                .backfill_project_agent_thread_index(project_id)
                .map_err(db_error)?
        } else {
            Vec::new()
        };
        let (changed, summarized, pending) = guard
            .index_project_agent_threads(project_id)
            .map_err(db_error)?;
        // A reindexed thread supersedes its backfill row. Only scan the bounded batch.
        upserted.retain(|row| {
            !changed
                .iter()
                .any(|entry| row["threadId"] == entry["threadId"])
        });
        upserted.extend(changed);
        if !upserted.is_empty() {
            publish_event(
                state,
                json!({
                    "type": "thread-index-upserted",
                    "projectId": project_id,
                    "threads": upserted,
                }),
            );
        }
        Ok((
            digest_input(guard, project_id).map_err(db_error)?,
            guard
                .get_project_agent_digest(project_id)
                .map_err(db_error)?
                .unwrap_or(Value::Null),
            summarized,
            pending,
        ))
    })?;
    let signature =
        |digest: &Value| content_sha256(&json!([profile_key, input, digest]).to_string());
    let unchanged = cache.as_ref().is_some_and(|(key, retry)| {
        *key == signature(&previous) && retry.map_or(true, |time| std::time::Instant::now() < time)
    });
    if !unchanged {
        // Document metadata and thread state invalidate the cache, but only send
        // recent activity and bounded task/thread references to the provider.
        let mut data = json!({
            "activity": input["activity"],
            "tasks": input["tasks"],
            "threadIds": input["threads"].as_array().into_iter().flatten()
                .take(100)
                .map(|row| &row["threadId"]).collect::<Vec<_>>(),
        });
        data["previousSummary"] = previous["summary"].clone();
        data["pinnedFocus"] = Value::Array(
            previous["focusItems"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|i| i["pinned"] == true)
                .map(|i| i["title"].clone())
                .collect(),
        );
        data["coverage"] = json!({"summarized":summarized,"pending":pending});
        let generation = crate::rpc::text_generation::generate(
            state,
            "projectAgent.refreshDigest",
            &json!({"textGenerationModelSelection":selection,"data":data}),
        )
        .await
        .map(|result| digest_output(result, &input))
        .map_err(|e| e.message.chars().take(1000).collect::<String>());
        if digest_profile_key(&crate::rpc::server_and_provider::load_settings(state)) != profile_key
        {
            return Err(RpcError::with_code(
                "Text generation settings changed during refresh.",
                "CONFLICT",
            ));
        }
        // Never hold SQLite across provider I/O. Reject a stale response, including
        // when the hub was deleted or a different digest replaced the previous row.
        with_db(state, |guard| {
            if !guard
                .get_project_json(project_id)
                .map_err(db_error)?
                .is_some_and(|p| p["kind"] == "group")
                || guard
                    .get_project_agent_digest(project_id)
                    .map_err(db_error)?
                    .unwrap_or(Value::Null)
                    != previous
                || digest_input(guard, project_id).map_err(db_error)? != input
            {
                return Err(RpcError::with_code(
                    "Project changed during digest generation. Refresh again.",
                    "CONFLICT",
                ));
            }
            let failed = generation.is_err();
            let digest = guard
                .refresh_project_agent_digest(project_id, summarized, pending, generation)
                .map_err(db_error)?;
            // Collapse rapid backfill/refresh pairs but allow recovery after transient errors.
            *cache = Some((
                signature(&digest),
                failed.then(|| std::time::Instant::now() + std::time::Duration::from_secs(30)),
            ));
            if previous != digest {
                publish_event(
                    state,
                    json!({ "type": "digest-upserted", "digest": digest }),
                );
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// TypeScript `PROJECT_AGENT_DIGEST_DEBOUNCE_MS`.
const DIGEST_DEBOUNCE: std::time::Duration = std::time::Duration::from_secs(60);

/// Hubs with a scheduled digest pass pending, and hubs whose debounce timer is armed.
#[derive(Default)]
pub(crate) struct DigestSchedule {
    pending: std::collections::HashSet<String>,
    timers: std::collections::HashSet<String>,
}

fn digest_schedule(state: &AppState) -> std::sync::MutexGuard<'_, DigestSchedule> {
    state
        .digest_schedule
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// TypeScript `scheduleDigest`: hub state changed, so regenerate the digest once the burst
/// settles. One debounce timer per hub; a schedule that lands while a generation runs
/// queues one more pass instead of being dropped.
pub(crate) fn schedule_digest(state: &AppState, project_id: &str) {
    {
        let mut schedule = digest_schedule(state);
        schedule.pending.insert(project_id.to_string());
        if !schedule.timers.insert(project_id.to_string()) {
            return;
        }
    }
    let state = state.clone();
    let project_id = project_id.to_string();
    tokio::spawn(async move {
        tokio::time::sleep(DIGEST_DEBOUNCE).await;
        drain_digest_queue(&state, &project_id).await;
    });
}

/// Generates until the hub's pending flag stays clear, then releases its timer (TypeScript
/// `runDigestQueue` plus the timer release).
async fn drain_digest_queue(state: &AppState, project_id: &str) {
    loop {
        digest_schedule(state).pending.remove(project_id);
        let lock = digest_lock(state, project_id).await;
        let mut cache = lock.lock().await;
        let hub = with_db(state, |guard| {
            guard
                .get_project_json(project_id)
                .map_err(|e| RpcError::new(e.to_string()))
        })
        .ok()
        .flatten()
        .is_some_and(|p| p["kind"] == "group");
        if !hub {
            break;
        }
        if let Err(err) = regenerate_digest(state, project_id, false, &mut cache).await {
            tracing::debug!(%project_id, err = %err.message, "scheduled digest skipped");
        }
        drop(cache);
        if !digest_schedule(state).pending.contains(project_id) {
            break;
        }
    }
    let rearm = {
        let mut schedule = digest_schedule(state);
        schedule.timers.remove(project_id);
        // A schedule that landed between the last pending check and the timer release.
        schedule.pending.contains(project_id)
    };
    if rearm {
        schedule_digest(state, project_id);
    }
}

async fn handle_refresh_digest(
    state: &AppState,
    params: Value,
    backfill: bool,
) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    require_hub(state, project_id)?;
    let lock = digest_lock(state, project_id).await;
    let mut cache = lock.lock().await;
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    require_hub(state, project_id)?;
    regenerate_digest(state, project_id, backfill, &mut cache).await?;
    let overview = build_overview(state, project_id)?;
    save_receipt(
        state,
        request_id,
        project_id,
        if backfill {
            "backfillSummaries"
        } else {
            "refreshDigest"
        },
        &overview,
    );
    Ok(overview)
}

fn handle_resolve_worker(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    let thread_id = req_str(&params, "threadId")?;
    let action = req_str(&params, "action")?;
    if action != "stop" && action != "retry" {
        return Err(RpcError::with_code(
            "action must be 'stop' or 'retry'",
            "INVALID_INPUT",
        ));
    }
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    let resolved = {
        let db = state
            .db
            .as_ref()
            .ok_or_else(|| RpcError::new("Database unavailable"))?;
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        if guard
            .get_project_agent_config_row(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .is_none()
        {
            return Err(RpcError::with_code(
                "Project coordinator not found.",
                "NOT_FOUND",
            ));
        }
        guard
            .resolve_project_agent_managed_worker(project_id, thread_id, action)
            .map_err(|e| RpcError::new(e.to_string()))?
    };
    if !resolved {
        return Err(RpcError::with_code(
            "Managed worker not found.",
            "NOT_FOUND",
        ));
    }
    let result = json!({ "resolved": resolved });
    save_receipt(state, request_id, project_id, "resolveWorker", &result);
    Ok(result)
}

// ---------------------------------------------------------------------------
// projectAgent.library.*
// ---------------------------------------------------------------------------

async fn handle_library_list(state: &AppState, params: Value) -> Result<Value, RpcError> {
    library_list(
        state,
        req_str(&params, "projectId")?,
        opt_str(&params, "relativePath"),
    )
    .await
}

/// TypeScript `libraryList`: the hub library's root and the entries under `relative_path`.
pub(crate) async fn library_list(
    state: &AppState,
    project_id: &str,
    relative_path: Option<&str>,
) -> Result<Value, RpcError> {
    let root_lock = state.library_locks.project_root_lock(project_id).await;
    let _rg = root_lock.lock().await;
    let resolved = resolve_group_library(state, project_id)?;
    let q_lock = state.library_locks.queue_lock(&resolved.root).await;
    let _qg = q_lock.lock().await;
    lib::ensure_library_repo(&resolved.root, project_id, resolved.is_managed).await?;
    let entries = lib::list_library_entries(&resolved.root, relative_path)?;
    Ok(json!({
        "root": resolved.root.to_string_lossy(),
        "entries": entries,
    }))
}

/// TypeScript `LIBRARY_ADD_MAX_FILES` and `LIBRARY_ADD_MAX_BYTES`.
const LIBRARY_ADD_MAX_FILES: usize = 10_000;
const LIBRARY_ADD_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// TypeScript `copyLibrarySourceTree`: walks with `lstat`, never follows a symlink, leaves
/// `.git` and `node_modules` folders behind, and stops at the file and byte caps.
fn copy_library_source_tree(source: &Path, target: &Path) -> Result<(), RpcError> {
    fn visit(
        src: &Path,
        dst: &Path,
        filter_name: bool,
        files: &mut usize,
        bytes: &mut u64,
    ) -> Result<(), RpcError> {
        let copy_failed = |_| RpcError::new("Failed to copy into the hub library.");
        let meta = std::fs::symlink_metadata(src).map_err(copy_failed)?;
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        if meta.is_dir() {
            let name = src
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if filter_name && (lib::is_git_dir_name(&name) || name == "node_modules") {
                return Ok(());
            }
            std::fs::create_dir_all(dst).map_err(copy_failed)?;
            for entry in std::fs::read_dir(src).map_err(copy_failed)? {
                let entry = entry.map_err(copy_failed)?;
                visit(
                    &entry.path(),
                    &dst.join(entry.file_name()),
                    true,
                    files,
                    bytes,
                )?;
            }
            return Ok(());
        }
        if !meta.is_file() {
            return Ok(());
        }
        *files += 1;
        *bytes += meta.len();
        if *files > LIBRARY_ADD_MAX_FILES {
            return Err(RpcError::with_code(
                format!("A library add is limited to {LIBRARY_ADD_MAX_FILES} files."),
                "INVALID_INPUT",
            ));
        }
        if *bytes > LIBRARY_ADD_MAX_BYTES {
            return Err(RpcError::with_code(
                format!(
                    "A library add is limited to {} MB total.",
                    LIBRARY_ADD_MAX_BYTES / (1024 * 1024)
                ),
                "INVALID_INPUT",
            ));
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(copy_failed)?;
        }
        std::fs::copy(src, dst).map_err(copy_failed)?;
        Ok(())
    }
    visit(source, target, false, &mut 0, &mut 0)
}

/// TypeScript `resolveLibraryCallerSource`: a library add copies only from inside the calling
/// thread's own workspace, resolved through real paths. Returns the source and the thread title.
fn resolve_library_caller_source(
    state: &AppState,
    thread_id: &str,
    source_path: &str,
) -> Result<(PathBuf, String), RpcError> {
    let (shell, project) = with_db(state, |guard| {
        let shell = guard
            .get_thread_shell_json(thread_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .ok_or_else(|| RpcError::with_code("Calling thread was not found.", "NOT_FOUND"))?;
        let project = guard
            .get_project_json(shell["projectId"].as_str().unwrap_or_default())
            .map_err(|e| RpcError::new(e.to_string()))?;
        Ok((shell, project))
    })?;
    // `@saint/shared/threadEnvironment` `resolveThreadWorkspaceCwd`.
    let text = |v: &Value| {
        v.as_str()
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    };
    let worktree = text(&shell["worktreePath"]);
    let working = text(&shell["workingDirectory"]);
    let project_cwd = project.as_ref().and_then(|p| text(&p["workspaceRoot"]));
    let workspace_root = if worktree.is_some() || shell["envMode"] == "worktree" {
        match (&worktree, &working) {
            (Some(worktree), Some(working))
                if !working
                    .replace('\\', "/")
                    .split('/')
                    .any(|part| part == "..")
                    && Path::new(working).starts_with(worktree) =>
            {
                Some(working.clone())
            }
            _ => worktree,
        }
    } else {
        working.or(project_cwd)
    }
    .ok_or_else(|| {
        RpcError::with_code("The calling thread has no workspace yet.", "INVALID_INPUT")
    })?;
    let candidate = if Path::new(source_path).is_absolute() {
        lib::lexical_normalize(Path::new(source_path))
    } else {
        lib::lexical_normalize(&Path::new(&workspace_root).join(source_path))
    };
    let (real_root, real_target) = match (
        std::fs::canonicalize(&workspace_root),
        std::fs::canonicalize(&candidate),
    ) {
        (Ok(root), Ok(target)) => (root, target),
        _ => {
            return Err(RpcError::with_code(
                format!("Library source \"{source_path}\" was not found in the workspace."),
                "NOT_FOUND",
            ))
        }
    };
    if !lib::is_contained_within(&real_root, &real_target) {
        return Err(RpcError::with_code(
            format!(
                "Library source \"{source_path}\" must stay inside the calling thread's workspace."
            ),
            "FORBIDDEN",
        ));
    }
    let relative = real_target
        .strip_prefix(&real_root)
        .unwrap_or(Path::new(""));
    if relative.as_os_str().is_empty() {
        return Err(RpcError::with_code(
            "Choose a file or folder inside the workspace, not the workspace root.",
            "INVALID_INPUT",
        ));
    }
    if relative
        .components()
        .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case(".git"))
    {
        return Err(RpcError::with_code(
            format!("Library source \"{source_path}\" cannot address repository metadata."),
            "FORBIDDEN",
        ));
    }
    Ok((
        real_target,
        shell["title"].as_str().unwrap_or_default().to_string(),
    ))
}

/// TypeScript `libraryAdd`: a hub thread copies a file or folder from its own workspace into
/// the hub library and commits it, replaying `request_id`.
pub(crate) async fn library_add(
    state: &AppState,
    actor: &crate::project_agent_documents::Actor<'_>,
    request_id: &str,
    project_id: &str,
    source_path: &str,
    destination_path: Option<&str>,
) -> Result<Value, RpcError> {
    use crate::project_agent_documents::ActorKind;
    crate::project_agent_documents::require_project_access(state, actor, project_id)?;
    if let Some(previous) = replay_receipt(state, request_id)? {
        return Ok(previous);
    }
    let root_lock = state.library_locks.project_root_lock(project_id).await;
    let _rg = root_lock.lock().await;
    let resolved = resolve_group_library(state, project_id)?;
    let (result, thread_title) = {
        let q_lock = state.library_locks.queue_lock(&resolved.root).await;
        let _qg = q_lock.lock().await;
        // Resolve inside the lock, so a swapped symlink cannot redirect the copy after the check.
        let Some(thread_id) = actor.thread_id.filter(|_| actor.kind != ActorKind::User) else {
            return Err(RpcError::with_code(
                "The library add tool runs from a hub thread or the coordinator.",
                "FORBIDDEN",
            ));
        };
        let (source, thread_title) = resolve_library_caller_source(state, thread_id, source_path)?;
        lib::ensure_library_repo(&resolved.root, project_id, resolved.is_managed).await?;
        if std::fs::symlink_metadata(&source).is_err() {
            return Err(RpcError::with_code(
                format!("Library source \"{source_path}\" was not found."),
                "NOT_FOUND",
            ));
        }
        let base_name = source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let requested =
            lib::normalize_library_relative_path(destination_path.unwrap_or(&base_name))?;
        let mut relative_path = requested.clone();
        if resolved.root.join(&requested).is_dir() {
            relative_path = format!("{requested}/{base_name}");
        }
        let target = lib::resolve_create_target_within_root(&resolved.root, &relative_path)?;
        let (copy_source, copy_target) = (source.clone(), target.clone());
        tokio::task::spawn_blocking(move || copy_library_source_tree(&copy_source, &copy_target))
            .await
            .map_err(|_| RpcError::new("Failed to copy into the hub library."))??;
        let commit_sha = lib::commit_library_change(
            &resolved.root,
            &format!("Add {relative_path} from {thread_title}"),
        )
        .await?;
        (
            json!({ "path": relative_path, "commitSha": commit_sha }),
            thread_title,
        )
    };
    let (root, remote_url, push_on_change) = (
        resolved.root.clone(),
        resolved.remote_url.clone(),
        resolved.push_on_change,
    );
    tokio::spawn(async move {
        lib::push_library_if_configured(&root, remote_url.as_deref(), push_on_change).await;
    });
    let actor_kind = if actor.kind == ActorKind::Coordinator {
        "coordinator"
    } else {
        "worker"
    };
    let task_id = crate::project_agent_documents::worker_task_id(state, actor)?;
    let activity = with_db(state, |guard| {
        guard
            .append_project_agent_activity(
                project_id,
                "document-written",
                actor_kind,
                actor.thread_id,
                None,
                task_id.as_deref(),
                None,
                &format!(
                    "Added {} to the library from {thread_title}",
                    result["path"].as_str().unwrap_or_default()
                ),
            )
            .map_err(|e| RpcError::new(e.to_string()))
    })?;
    publish_event(
        state,
        json!({ "type": "activity-appended", "activity": activity }),
    );
    save_receipt(state, request_id, project_id, "libraryAdd", &result);
    Ok(result)
}

/// `/api/library/upload`: saves a file under the library's own history, so a file of the same
/// name can be restored.
pub(crate) async fn library_upload(
    state: &AppState,
    project_id: &str,
    directory: &str,
    name: &str,
    body: &[u8],
) -> Result<Value, RpcError> {
    if lib::normalize_library_relative_path(name)? != name || name.contains('/') {
        return Err(RpcError::with_code(
            "Library upload name must be a file name, not a path.",
            "INVALID",
        ));
    }
    let relative_path = match directory {
        "" => name.to_string(),
        directory => format!(
            "{}/{name}",
            lib::normalize_library_relative_path(directory)?
        ),
    };
    let root_lock = state.library_locks.project_root_lock(project_id).await;
    let _rg = root_lock.lock().await;
    let resolved = resolve_group_library(state, project_id)?;
    let q_lock = state.library_locks.queue_lock(&resolved.root).await;
    let _qg = q_lock.lock().await;
    lib::ensure_library_repo(&resolved.root, project_id, resolved.is_managed).await?;
    let target = lib::resolve_create_target_within_root(&resolved.root, &relative_path)?;
    crate::keybindings::write_file_atomically(&target, body)
        .map_err(|e| RpcError::new(format!("Failed to save library file: {e}")))?;
    lib::commit_library_change(&resolved.root, &format!("Add {relative_path}")).await?;
    let (locks, root) = (state.library_locks.clone(), resolved.root.clone());
    tokio::spawn(async move {
        let q_lock = locks.queue_lock(&root).await;
        let _qg = q_lock.lock().await;
        let remote = resolved.remote_url.as_deref();
        lib::push_library_if_configured(&root, remote, resolved.push_on_change).await;
    });
    Ok(json!({
        "name": name,
        "relativePath": relative_path,
        "kind": "file",
        "sizeBytes": body.len(),
        "modifiedAt": now_iso(),
    }))
}

async fn handle_library_mkdir(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let project_id = req_str(&params, "projectId")?;
    let relative_path = req_str(&params, "relativePath")?;
    let root_lock = state.library_locks.project_root_lock(project_id).await;
    let _rg = root_lock.lock().await;
    let resolved = resolve_group_library(state, project_id)?;
    let q_lock = state.library_locks.queue_lock(&resolved.root).await;
    let _qg = q_lock.lock().await;
    lib::ensure_library_repo(&resolved.root, project_id, resolved.is_managed).await?;
    let commit_sha = lib::create_library_directory(&resolved.root, relative_path).await?;
    lib::push_library_if_configured(
        &resolved.root,
        resolved.remote_url.as_deref(),
        resolved.push_on_change,
    )
    .await;
    Ok(json!({ "commitSha": commit_sha }))
}

async fn handle_library_rename(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let project_id = req_str(&params, "projectId")?;
    let from = req_str(&params, "from")?;
    let to = req_str(&params, "to")?;
    let root_lock = state.library_locks.project_root_lock(project_id).await;
    let _rg = root_lock.lock().await;
    let resolved = resolve_group_library(state, project_id)?;
    let q_lock = state.library_locks.queue_lock(&resolved.root).await;
    let _qg = q_lock.lock().await;
    lib::ensure_library_repo(&resolved.root, project_id, resolved.is_managed).await?;
    let commit_sha = lib::rename_library_entry(&resolved.root, from, to).await?;
    lib::push_library_if_configured(
        &resolved.root,
        resolved.remote_url.as_deref(),
        resolved.push_on_change,
    )
    .await;
    Ok(json!({ "commitSha": commit_sha }))
}

async fn handle_library_delete(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let project_id = req_str(&params, "projectId")?;
    let relative_path = req_str(&params, "relativePath")?;
    let root_lock = state.library_locks.project_root_lock(project_id).await;
    let _rg = root_lock.lock().await;
    let resolved = resolve_group_library(state, project_id)?;
    let q_lock = state.library_locks.queue_lock(&resolved.root).await;
    let _qg = q_lock.lock().await;
    lib::ensure_library_repo(&resolved.root, project_id, resolved.is_managed).await?;
    let commit_sha = lib::delete_library_entry(&resolved.root, relative_path).await?;
    lib::push_library_if_configured(
        &resolved.root,
        resolved.remote_url.as_deref(),
        resolved.push_on_change,
    )
    .await;
    Ok(json!({ "commitSha": commit_sha }))
}

async fn handle_library_history(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let project_id = req_str(&params, "projectId")?;
    let relative_path = opt_str(&params, "relativePath");
    let root_lock = state.library_locks.project_root_lock(project_id).await;
    let _rg = root_lock.lock().await;
    let resolved = resolve_group_library(state, project_id)?;
    let q_lock = state.library_locks.queue_lock(&resolved.root).await;
    let _qg = q_lock.lock().await;
    lib::ensure_library_repo(&resolved.root, project_id, resolved.is_managed).await?;
    let commits = lib::library_history(&resolved.root, relative_path).await?;
    Ok(json!({
        "root": resolved.root.to_string_lossy(),
        "commits": commits,
    }))
}

async fn handle_library_restore(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let project_id = req_str(&params, "projectId")?;
    let relative_path = req_str(&params, "relativePath")?;
    let sha = req_str(&params, "sha")?;
    let root_lock = state.library_locks.project_root_lock(project_id).await;
    let _rg = root_lock.lock().await;
    let resolved = resolve_group_library(state, project_id)?;
    let q_lock = state.library_locks.queue_lock(&resolved.root).await;
    let _qg = q_lock.lock().await;
    lib::ensure_library_repo(&resolved.root, project_id, resolved.is_managed).await?;
    let commit_sha = lib::restore_library_entry(&resolved.root, relative_path, sha).await?;
    lib::push_library_if_configured(
        &resolved.root,
        resolved.remote_url.as_deref(),
        resolved.push_on_change,
    )
    .await;
    Ok(json!({ "commitSha": commit_sha }))
}

async fn handle_library_status(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let project_id = req_str(&params, "projectId")?;
    let root_lock = state.library_locks.project_root_lock(project_id).await;
    let _rg = root_lock.lock().await;
    let resolved = resolve_group_library(state, project_id)?;
    let (last_push_at, last_push_error) = lib::read_library_push_status(&resolved.root);
    Ok(json!({
        "root": resolved.root.to_string_lossy(),
        "remoteConfigured": resolved.remote_url.is_some(),
        "lastPushAt": last_push_at,
        "lastPushError": last_push_error,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinator_greeting_matches_typescript_ids_and_names() {
        assert_eq!(
            coordinator_welcome_message_id("thread-1"),
            "f98b6f6a-c41a-5118-88cf-958ae6178437"
        );
        let home = std::path::Path::new("/home/alex/");
        assert_eq!(
            coordinator_welcome_display_name(Some("  Sam "), home),
            "Sam"
        );
        assert_eq!(coordinator_welcome_display_name(None, home), "alex");
        assert_eq!(
            coordinator_welcome_display_name(Some(""), std::path::Path::new("C:\\Users\\kim")),
            "kim"
        );
        assert_eq!(
            coordinator_welcome_display_name(None, std::path::Path::new("/")),
            "there"
        );
    }

    /// A server state rooted in a fresh temp directory.
    fn isolated_state() -> (AppState, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("saint-pa-test-{}", Uuid::new_v4()));
        let mut cfg = crate::config::ServerConfig::from_env_and_args();
        cfg.base_dir = tmp.clone();
        cfg.state_dir = tmp.join("userdata");
        cfg.db_path = tmp.join("userdata").join("state.sqlite");
        cfg.settings_path = tmp.join("userdata").join("settings.json");
        cfg.keybindings_path = tmp.join("userdata").join("keybindings.json");
        cfg.attachments_dir = tmp.join("userdata").join("attachments");
        cfg.worktrees_dir = tmp.join("worktrees");
        cfg.logs_dir = tmp.join("userdata").join("logs");
        cfg.groups_workspace_root = tmp.join("groups");
        cfg.studio_workspace_root = tmp.join("studio");
        // Keeps a deleted hub's library out of the real user's trash.
        cfg.home_dir = tmp.join("home");
        cfg.upstream_url = None;
        cfg.host = "127.0.0.1".into();
        cfg.public_url = None;
        cfg.auth_token = None;
        (AppState::from_config(cfg), tmp)
    }

    #[tokio::test]
    async fn hubs_with_the_same_title_get_a_folder_each() {
        let (state, tmp) = isolated_state();
        let mut roots = Vec::new();
        for (id, title) in [("a", "Đội Hub thử"), ("b", "đội hub thử"), ("c", "日本")] {
            crate::rpc::orchestration::dispatch_command(
                state.clone().into(),
                json!({
                    "type": "project.create", "commandId": format!("create-{id}"), "projectId": id,
                    "kind": "group", "title": title, "workspaceRoot": "/elsewhere",
                    "createWorkspaceRootIfMissing": true,
                }),
            )
            .await
            .unwrap();
            let db = state.db.as_ref().unwrap().lock().unwrap();
            let project = db.get_project_json(id).unwrap().unwrap();
            roots.push(project["workspaceRoot"].as_str().unwrap().to_string());
            assert!(std::path::Path::new(&roots[roots.len() - 1])
                .join("AGENTS.md")
                .is_file());
        }
        let names: Vec<_> = roots
            .iter()
            .filter_map(|root| std::path::Path::new(root).file_name())
            .collect();
        assert_eq!(names, ["doi-hub-thu", "doi-hub-thu-2", "group"]);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn an_uploaded_file_joins_the_library_history() {
        let (state, tmp) = isolated_state();
        configured_hub(&state, &tmp).await;
        let upload = |directory: &'static str, name: &'static str, body: &'static str| {
            let state = state.clone();
            async move { library_upload(&state, "hub-1", directory, name, body.as_bytes()).await }
        };
        upload("Notes", "a.txt", "one").await.unwrap();
        let entry = upload("Notes", "a.txt", "two").await.unwrap();
        assert_eq!(entry["relativePath"], "Notes/a.txt");
        let path = json!({ "projectId": "hub-1", "relativePath": "Notes/a.txt" });
        let history = handle_library_history(&state, path).await.unwrap();
        assert_eq!(history["commits"].as_array().unwrap().len(), 2, "{history}");
        let root = PathBuf::from(history["root"].as_str().unwrap());
        assert_eq!(std::fs::read(root.join("Notes/a.txt")).unwrap(), b"two");
        for (directory, name) in [
            (".git/hooks", "post-commit"),
            ("", ".git/hooks/post-commit"),
            ("..", "a.txt"),
            ("", "Notes/b.txt"),
        ] {
            let refused = upload(directory, name, "bad").await;
            assert!(refused.is_err(), "{directory} {name}");
        }
        assert!(!root.join(".git/hooks/post-commit").exists());
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// Registers group project `hub-1` and configures its coordinator; returns the
    /// coordinator thread and heartbeat automation ids.
    async fn configured_hub(state: &AppState, tmp: &std::path::Path) -> (String, String) {
        let now = now_iso();
        let hub_dir = tmp.join("groups").join("hub-1");
        std::fs::create_dir_all(&hub_dir).unwrap();
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .upsert_project(
                "hub-1",
                "group",
                "Hub One",
                hub_dir.to_str().unwrap(),
                None,
                "[]",
                false,
                None,
                &now,
                &now,
            )
            .unwrap();
        let overview = handle(
            state,
            "projectAgent.configure",
            json!({
                "requestId": "req-cfg",
                "projectId": "hub-1",
                "coordinatorName": "Coord",
                "coordinatorModelSelection": { "provider": "codex", "model": "gpt-5.4" },
            }),
        )
        .await
        .expect("configure hub");
        (
            overview["config"]["coordinatorThreadId"]
                .as_str()
                .expect("coordinator thread")
                .to_string(),
            overview["config"]["automationId"]
                .as_str()
                .expect("automation")
                .to_string(),
        )
    }

    fn simulate_heartbeat_on_store(db: &saint_sqlite::SqliteStore, automation_id: &str) {
        db.update_automation_full(
            automation_id,
            &AutomationUpdateParams {
                prompt: Some(String::new()),
                ..AutomationUpdateParams::default()
            },
        )
        .unwrap();
    }

    fn heartbeat_runs(state: &AppState, automation_id: &str) -> Vec<Value> {
        let mut runs: Vec<Value> = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .list_automation_runs_json(Some("hub-1"))
            .unwrap()
            .into_iter()
            .filter(|r| r["automationId"] == automation_id)
            .collect();
        runs.sort_by(|a, b| a["createdAt"].as_str().cmp(&b["createdAt"].as_str()));
        runs
    }

    fn activity_summaries(state: &AppState, kind: &str) -> Vec<String> {
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .list_project_agent_activity("hub-1", None, 100)
            .unwrap()
            .0
            .into_iter()
            .filter(|a| a["kind"] == kind)
            .map(|a| a["summary"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn domain_event(sequence: i64, event_type: &str, payload: Value) -> Value {
        json!({
            "sequence": sequence,
            "eventId": format!("ev-{sequence}"),
            "aggregateKind": "thread",
            "aggregateId": payload["threadId"],
            "type": event_type,
            "occurredAt": now_iso(),
            "commandId": null,
            "payload": payload,
        })
    }

    fn request_event(sequence: i64, thread_id: &str, kind: &str) -> Value {
        domain_event(
            sequence,
            "thread.activity-appended",
            json!({ "threadId": thread_id, "activity": { "kind": kind, "turnId": null } }),
        )
    }

    async fn wait_for(mut check: impl FnMut() -> bool) {
        for _ in 0..200 {
            if check() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("condition not reached");
    }

    #[tokio::test]
    async fn worker_events_wake_the_coordinator_once_per_burst_and_queue_while_busy() {
        let (state, tmp) = isolated_state();
        let (coordinator, automation_id) = configured_hub(&state, &tmp).await;
        let now = now_iso();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            // An empty prompt records runs without starting provider turns, so the test
            // drives the coordinator's turn state itself.
            simulate_heartbeat_on_store(&db, &automation_id);
            db.upsert_thread(
                "worker-1",
                "hub-1",
                "Worker",
                "{}",
                "full-access",
                "default",
                None,
                None,
                "local",
                &now,
                &now,
            )
            .unwrap();
        }
        let shared = std::sync::Arc::new(state.clone());
        wake::spawn_wake_reactor(shared.clone());
        let inbox_len = |state: &AppState| {
            state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .list_project_agent_inbox_after("hub-1", None, None, 50)
                .unwrap()
                .len()
        };

        // A routine session change on an unmanaged hub thread is recorded but wakes nobody.
        let orchestration = &state.events.orchestration;
        orchestration
            .send(domain_event(
                101,
                "thread.session-set",
                json!({ "threadId": "worker-1", "session": { "status": "ready" } }),
            ))
            .unwrap();
        wait_for(|| inbox_len(&state) == 1).await;
        wake::process_pending_wakes(&shared, "hub-1").await.unwrap();
        assert!(heartbeat_runs(&state, &automation_id).is_empty());

        // An approval request on it wakes the coordinator through the heartbeat.
        orchestration
            .send(request_event(102, "worker-1", "approval.requested"))
            .unwrap();
        wait_for(|| heartbeat_runs(&state, &automation_id).len() == 1).await;
        let first_run = heartbeat_runs(&state, &automation_id)[0].clone();
        assert_eq!(first_run["trigger"]["type"], "manual");
        assert_eq!(first_run["threadId"], coordinator.as_str());

        // A burst while that run is still starting stays queued; a replayed event is ignored.
        for event in [
            request_event(103, "worker-1", "user-input.requested"),
            request_event(104, "worker-1", "approval.requested"),
            request_event(102, "worker-1", "approval.requested"),
        ] {
            orchestration.send(event).unwrap();
        }
        wait_for(|| inbox_len(&state) == 4).await;
        wake::process_pending_wakes(&shared, "hub-1").await.unwrap();
        assert_eq!(heartbeat_runs(&state, &automation_id).len(), 1);

        // The run's turn landed and is running: the coordinator is busy.
        let run_message = first_run["messageId"].as_str().unwrap().to_string();
        let set_turn = |turn: &str, message: &str, turn_state: &str, completed: Option<&str>| {
            state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .upsert_projection_turn(
                    &coordinator,
                    turn,
                    Some(message),
                    None,
                    turn_state,
                    &now_iso(),
                    Some(&now_iso()),
                    completed,
                    None,
                    None,
                    None,
                    "[]",
                )
                .unwrap();
        };
        set_turn("turn-r1", &run_message, "running", None);
        wake::process_pending_wakes(&shared, "hub-1").await.unwrap();
        assert_eq!(heartbeat_runs(&state, &automation_id).len(), 1);

        // Once it completes, the whole queued burst goes out as ONE continuation; the
        // heartbeat's own finished run does not hold it in the activity cooldown.
        set_turn("turn-r1", &run_message, "completed", Some(&now_iso()));
        wake::process_pending_wakes(&shared, "hub-1").await.unwrap();
        assert_eq!(heartbeat_runs(&state, &automation_id).len(), 2);
        wake::process_pending_wakes(&shared, "hub-1").await.unwrap();
        assert_eq!(heartbeat_runs(&state, &automation_id).len(), 2);
        let enqueued = activity_summaries(&state, "wake-enqueued");
        assert_eq!(enqueued.len(), 2, "{enqueued:?}");
        assert!(enqueued
            .iter()
            .all(|s| s.starts_with("Dispatched coordinator continuation ")));
        let cursor = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .get_project_agent_wake_cursor("hub-1")
            .unwrap();
        assert!(!cursor.coordinator_busy);
        assert!(cursor.frozen_from_inbox_id.is_none());

        // A user turn that just finished on the coordinator holds the next wake in the
        // heartbeat's activity cooldown.
        let second_message = heartbeat_runs(&state, &automation_id)[1]["messageId"]
            .as_str()
            .unwrap()
            .to_string();
        set_turn("turn-r2", &second_message, "completed", Some(&now_iso()));
        set_turn("turn-user", "user-msg-1", "completed", Some(&now_iso()));
        orchestration
            .send(request_event(105, "worker-1", "approval.requested"))
            .unwrap();
        wait_for(|| inbox_len(&state) == 5).await;
        wake::process_pending_wakes(&shared, "hub-1").await.unwrap();
        assert_eq!(heartbeat_runs(&state, &automation_id).len(), 2);

        // A paused hub records events but never wakes; resuming re-drives them.
        handle(
            &state,
            "projectAgent.pause",
            json!({ "requestId": "req-pause", "projectId": "hub-1" }),
        )
        .await
        .unwrap();
        // The heartbeat's own run finishes last, so the cooldown no longer applies.
        set_turn("turn-r2b", &second_message, "completed", Some(&now_iso()));
        orchestration
            .send(request_event(106, "worker-1", "approval.requested"))
            .unwrap();
        wait_for(|| inbox_len(&state) == 6).await;
        wake::process_pending_wakes(&shared, "hub-1").await.unwrap();
        assert_eq!(heartbeat_runs(&state, &automation_id).len(), 2);
        handle(
            &state,
            "projectAgent.resume",
            json!({ "requestId": "req-resume", "projectId": "hub-1" }),
        )
        .await
        .unwrap();
        // Both events recorded meanwhile go out in one continuation.
        wait_for(|| heartbeat_runs(&state, &automation_id).len() == 3).await;
        wake::process_pending_wakes(&shared, "hub-1").await.unwrap();
        assert_eq!(heartbeat_runs(&state, &automation_id).len(), 3);
        assert_eq!(activity_summaries(&state, "wake-enqueued").len(), 3);
    }

    #[tokio::test]
    async fn deleting_a_hub_removes_its_threads_automations_and_generated_workspace() {
        let (state, tmp) = isolated_state();
        let (coordinator, automation_id) = configured_hub(&state, &tmp).await;
        let now = now_iso();
        let model = r#"{"provider":"codex","model":"gpt-5.4"}"#;
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            for (thread, project) in [("hub-thread", "hub-1"), ("repo-worker", "repo-1")] {
                db.upsert_thread(
                    thread,
                    project,
                    thread,
                    model,
                    "full-access",
                    "default",
                    None,
                    None,
                    "local",
                    &now,
                    &now,
                )
                .unwrap();
                db.upsert_project_agent_thread_index(
                    "hub-1", thread, false, false, "pending", None, None,
                )
                .unwrap();
            }
        }
        let hub_dir = tmp.join("groups").join("hub-1");
        ensure_group_workspace_instructions(&hub_dir);
        let library = lib::default_library_root(&state.config.state_dir, "hub-1");
        lib::ensure_library_repo(&library, "hub-1", true)
            .await
            .unwrap();
        std::fs::write(library.join("notes.md"), "kept").unwrap();

        // Discarding as "still empty" is refused once the hub holds anything.
        let refused = handle(
            &state,
            "projectAgent.delete",
            json!({
                "requestId": "req-discard",
                "projectId": "hub-1",
                "confirmName": "Hub One",
                "requireEmpty": true,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            refused.code.as_deref(),
            Some("CONFLICT"),
            "{}",
            refused.message
        );

        let result = handle(
            &state,
            "projectAgent.delete",
            json!({ "requestId": "req-del", "projectId": "hub-1", "confirmName": "Hub One" }),
        )
        .await
        .unwrap();
        assert_eq!(result["deletedProjectId"], "hub-1");
        assert!(result["workspaceLeftOnDiskPath"].is_null());
        assert!(
            !hub_dir.exists(),
            "a workspace holding only generated files goes"
        );
        let db = state.db.as_ref().unwrap().lock().unwrap();
        let deleted = |id: &str| {
            db.get_thread_json(id)
                .unwrap()
                .map_or(true, |t| !t["deletedAt"].is_null())
        };
        assert!(deleted(&coordinator) && deleted("hub-thread"));
        assert!(!deleted("repo-worker"), "linked-repo workers keep running");
        assert!(db.get_automation_json(&automation_id).unwrap().is_none());
        assert!(db.get_project_agent_config_row("hub-1").unwrap().is_none());
        // The library is never deleted: trashed where a trash exists, else left and reported.
        if cfg!(windows) {
            assert_eq!(
                result["libraryLeftOnDiskPath"].as_str(),
                Some(library.to_string_lossy().as_ref())
            );
            assert!(library.join("notes.md").exists());
        } else {
            assert!(result["libraryLeftOnDiskPath"].is_null());
            assert!(!library.exists());
        }
    }

    #[test]
    fn group_workspace_cleanup_keeps_user_files_and_foreign_folders() {
        let tmp = std::env::temp_dir().join(format!("saint-ws-cleanup-{}", Uuid::new_v4()));
        let groups = tmp.join("groups");
        let generated = groups.join("generated");
        let edited = groups.join("edited");
        let nested = groups.join("outer").join("inner");
        for dir in [&generated, &edited, &nested] {
            std::fs::create_dir_all(dir).unwrap();
            ensure_group_workspace_instructions(dir);
        }
        std::fs::write(edited.join("AGENTS.md"), "my notes").unwrap();
        assert_eq!(cleanup_group_workspace_root(&generated, &groups), None);
        assert!(!generated.exists());
        assert_eq!(
            cleanup_group_workspace_root(&edited, &groups),
            Some(edited.clone())
        );
        assert!(edited.join("CLAUDE.md").exists());
        assert_eq!(cleanup_group_workspace_root(&nested, &groups), None);
        assert!(
            nested.exists(),
            "only direct children of the Groups root are removed"
        );
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn hub_lifecycle_parks_automations_and_moves_only_the_hubs_threads() {
        let (state, tmp) = isolated_state();
        let (coordinator, automation_id) = configured_hub(&state, &tmp).await;
        let now = now_iso();
        let model = r#"{"provider":"codex","model":"gpt-5.4"}"#;
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            for (thread, project) in [("hub-thread", "hub-1"), ("repo-worker", "repo-1")] {
                db.upsert_thread(
                    thread,
                    project,
                    thread,
                    model,
                    "full-access",
                    "default",
                    None,
                    None,
                    "local",
                    &now,
                    &now,
                )
                .unwrap();
                db.upsert_project_agent_thread_index(
                    "hub-1", thread, false, false, "pending", None, None,
                )
                .unwrap();
            }
        }
        let call = |method: &'static str, request: &'static str| {
            let state = state.clone();
            async move {
                handle(
                    &state,
                    method,
                    json!({ "requestId": request, "projectId": "hub-1" }),
                )
                .await
                .unwrap()
            }
        };
        let enabled = |id: &str| {
            state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .get_automation_json(id)
                .unwrap()
                .unwrap()["enabled"]
                == true
        };
        let archived = |id: &str| {
            !state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .get_thread_json(id)
                .unwrap()
                .unwrap()["archivedAt"]
                .is_null()
        };
        assert!(enabled(&automation_id));

        let paused = call("projectAgent.pause", "req-p1").await;
        assert!(paused["config"]["pausedAt"].is_string());
        assert_eq!(
            paused["config"]["pausedAutomationIds"],
            json!([automation_id])
        );
        assert!(!enabled(&automation_id));
        let refused = handle(
            &state,
            "projectAgent.restartCoordinator",
            json!({ "requestId": "req-rc0", "projectId": "hub-1" }),
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code.as_deref(), Some("CONFLICT"));
        // Pausing twice keeps the record of what the first pause turned off.
        let again = call("projectAgent.pause", "req-p2").await;
        assert_eq!(
            again["config"]["pausedAutomationIds"],
            json!([automation_id])
        );
        assert_eq!(again["config"]["revision"], paused["config"]["revision"]);

        // Archiving a paused hub, then unarchiving it, keeps its automations off.
        let archived_hub = call("projectAgent.archive", "req-a1").await;
        assert!(archived_hub["config"]["archivedAt"].is_string());
        assert_eq!(archived_hub["config"]["enabled"], true);
        assert!(archived(&coordinator) && archived("hub-thread"));
        assert!(
            !archived("repo-worker"),
            "linked-repo workers stay untouched"
        );
        let unarchived = call("projectAgent.unarchive", "req-u1").await;
        assert!(unarchived["config"]["archivedAt"].is_null());
        assert_eq!(
            unarchived["config"]["pausedAutomationIds"],
            json!([automation_id])
        );
        assert!(!enabled(&automation_id));
        assert!(!archived(&coordinator) && !archived("hub-thread"));

        let resumed = call("projectAgent.resume", "req-r1").await;
        assert!(resumed["config"]["pausedAt"].is_null());
        assert_eq!(resumed["config"]["pausedAutomationIds"], json!([]));
        assert!(enabled(&automation_id));

        // Restarting keeps the coordinator's thread and runs its heartbeat now. An empty
        // prompt records the run without starting a provider turn.
        simulate_heartbeat_on_store(&state.db.as_ref().unwrap().lock().unwrap(), &automation_id);
        // Hold reactor delivery until the restart snapshot and receipt are complete.
        let mut events = state.events.orchestration.subscribe();
        let restarted = call("projectAgent.restartCoordinator", "req-rc1").await;
        let skipped = |overview: &Value| {
            overview["recentOutcomes"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|entry| entry["kind"] == "wake-skipped")
                .count()
        };
        assert_eq!(skipped(&restarted), 0);
        let shared = std::sync::Arc::new(state.clone());
        for (index, kind) in ["thread.session-stop-requested", "thread.session-set"]
            .iter()
            .enumerate()
        {
            let event = events.try_recv().unwrap();
            assert_eq!(event["type"], *kind);
            assert_eq!(event["aggregateId"], coordinator);
            wake::handle_orchestration_event(&shared, &event).await;
            assert_eq!(
                skipped(&build_overview(&state, "hub-1").unwrap()),
                index + 1
            );
        }
        assert_eq!(
            call("projectAgent.restartCoordinator", "req-rc1").await,
            restarted
        );
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert_eq!(restarted["config"]["coordinatorThreadId"], coordinator);
        assert_eq!(heartbeat_runs(&state, &automation_id).len(), 1);
        assert_eq!(
            activity_summaries(&state, "config-updated"),
            [
                "Restarted coordinator.",
                "Resumed hub.",
                "Unarchived hub.",
                "Archived hub.",
                "Paused hub.",
                "Configured Project Coordinator."
            ]
        );
    }

    #[tokio::test]
    async fn task_update_commits_activity_and_receipt_only_with_the_revision() {
        let (state, tmp) = isolated_state();
        configured_hub(&state, &tmp).await;
        let goal = handle_start_goal(
            &state,
            json!({"requestId":"goal","projectId":"hub-1","objective":"Ship"}),
        )
        .unwrap();
        let task = handle_create_task(
            &state,
            json!({"requestId":"task","projectId":"hub-1","goalId":goal["id"],"title":"Before"}),
        )
        .unwrap();
        let update = json!({"requestId":"edit","projectId":"hub-1","taskId":task["id"],"expectedRevision":1,"title":"After"});
        for (table, action) in [
            ("project_agent_tasks", "UPDATE"),
            ("project_agent_activity", "INSERT"),
            ("project_agent_receipts", "INSERT"),
        ] {
            let sql = if action == "UPDATE" {
                "RAISE(IGNORE)"
            } else {
                "RAISE(ABORT, 'write failed')"
            };
            state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .connection()
                .execute_batch(&format!(
                "CREATE TEMP TRIGGER deny_write BEFORE {action} ON {table} BEGIN SELECT {sql}; END;"
            ))
                .unwrap();
            let err = handle_update_task(&state, update.clone()).unwrap_err();
            if action == "UPDATE" {
                assert_eq!(err.code.as_deref(), Some("CONFLICT"));
            }
            assert!(replay_receipt(&state, "edit").unwrap().is_none());
            assert!(activity_summaries(&state, "task-updated").is_empty());
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.connection()
                .execute_batch("DROP TRIGGER deny_write")
                .unwrap();
            assert_eq!(
                db.get_project_agent_task("hub-1", task["id"].as_str().unwrap())
                    .unwrap()
                    .unwrap(),
                task
            );
        }
        let saved = handle_update_task(&state, update.clone()).unwrap();
        assert_eq!(saved["revision"], 2);
        assert_eq!(handle_update_task(&state, update.clone()).unwrap(), saved);
        let mut other = update.clone();
        other["projectId"] = json!("other");
        assert_eq!(
            handle_update_task(&state, other)
                .unwrap_err()
                .code
                .as_deref(),
            Some("CONFLICT")
        );
        let mut stale = update;
        stale["requestId"] = json!("stale");
        assert_eq!(
            handle_update_task(&state, stale)
                .unwrap_err()
                .code
                .as_deref(),
            Some("CONFLICT")
        );
        assert_eq!(activity_summaries(&state, "task-updated").len(), 1);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn stop_goal_audits_only_real_coordinator_interrupts_even_on_replay() {
        for live in [false, true] {
            let (state, tmp) = isolated_state();
            let state = std::sync::Arc::new(state);
            let (coordinator, _) = configured_hub(&state, &tmp).await;
            let goal = handle_start_goal(
                &state,
                json!({"requestId":"goal","projectId":"hub-1","objective":"Ship"}),
            )
            .unwrap();
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            if live {
                state
                    .active_turn_cancels
                    .lock()
                    .await
                    .insert(coordinator.clone(), tx);
            }
            let mut events = state.events.orchestration.subscribe();
            let stop = json!({"requestId":"stop","projectId":"hub-1","goalId":goal["id"],"expectedRevision":1});
            for _ in 0..2 {
                handle(&state, "projectAgent.stopGoal", stop.clone())
                    .await
                    .unwrap();
            }
            if live {
                rx.try_recv().unwrap();
            }
            // Drain the actual events synchronously so reactor scheduling cannot skew the count.
            let mut interrupts = 0;
            while let Ok(event) = events.try_recv() {
                if event["aggregateId"] == coordinator {
                    assert_eq!(event["type"], "thread.turn-interrupt-requested");
                    interrupts += 1;
                    wake::handle_orchestration_event(&state, &event).await;
                }
            }
            assert_eq!(interrupts, usize::from(live));
            assert_eq!(activity_summaries(&state, "wake-skipped").len(), interrupts);
            let _ = std::fs::remove_dir_all(tmp);
        }
    }

    #[tokio::test]
    async fn stop_goal_survives_ws_disconnect_and_clears_only_goal_queues() {
        use crate::http_native::{WS_PROTOCOL_EPOCH, WS_PROTOCOL_MAX_REVISION};
        use futures_util::{SinkExt, StreamExt};
        use std::sync::atomic::Ordering;
        use tokio_tungstenite::{connect_async, tungstenite::Message};
        let (state, tmp) = isolated_state();
        let (coordinator, _) = configured_hub(&state, &tmp).await;
        let goal = handle_start_goal(
            &state,
            json!({"requestId":"goal","projectId":"hub-1","objective":"Ship"}),
        )
        .unwrap();
        for worker in ["worker-a", "worker-b", "queued", "finished", "idle"] {
            let task = handle_create_task(
                &state,
                json!({"requestId":worker,"projectId":"hub-1","goalId":goal["id"],"title":worker}),
            )
            .unwrap();
            state.db.as_ref().unwrap().lock().unwrap().connection().execute(
                "UPDATE project_agent_tasks SET assigned_thread_id=?1,status=?2 WHERE task_id=?3",
                [worker,if worker=="finished" {"done"} else {"running"},task["id"].as_str().unwrap()]
            ).unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url=format!("ws://{}/ws?x-saint-protocol-epoch={WS_PROTOCOL_EPOCH}&x-saint-protocol-revision={WS_PROTOCOL_MAX_REVISION}&x-saint-server-instance={}",listener.local_addr().unwrap(),state.config.server_instance_id);
        let app = crate::build_router(state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (mut client, _) = connect_async(&url).await.unwrap();
        for id in ["worker-a", "queued", "unrelated"] {
            for n in 0..2 {
                state
                    .turn_runtime
                    .enqueue_turn(
                        id,
                        crate::provider_runtime::QueuedTurnItem {
                            additional_directories: vec![],
                            command_id: None,
                            message_id: format!("msg-{n}"),
                            turn_id: format!("turn-{n}"),
                            model_selection: json!({"provider":"codex","model":"gpt-5.4"}),
                            runtime_mode: "read-only".into(),
                            interaction_mode: "default".into(),
                            prompt: "queued".into(),
                            image_attachments: vec![],
                            all_attachment_paths: vec![],
                            cwd: None,
                            waits_for_tasks: true,
                            joins_live_turn: false,
                            dispatch_origin: None,
                            source_proposed_plan: None,
                        },
                    )
                    .await;
            }
        }
        let mut events = state.events.orchestration.subscribe();
        let mut live = Vec::new();
        for id in ["worker-a", "worker-b"] {
            let (tx, rx) = tokio::sync::oneshot::channel();
            state
                .turn_runtime
                .register_active_turn(&state, id, "active", tx, None)
                .await;
            live.push(rx);
        }
        // Hold the legacy cancellation map until the connection guard has dropped.
        let mut cancels = state.active_turn_cancels.lock().await;
        let (tx, rx) = tokio::sync::oneshot::channel();
        cancels.insert(coordinator.clone(), tx);
        live.push(rx);
        for id in ["finished", "unrelated"] {
            let (tx, _rx) = tokio::sync::oneshot::channel();
            cancels.insert(id.into(), tx);
        }
        let stop = json!({"requestId":"stop","projectId":"hub-1","goalId":goal["id"],"expectedRevision":1});
        let request=Message::Text(json!({"_tag":"Request","id":"1","tag":"projectAgent.stopGoal","payload":stop,"headers":[]}).to_string().into());
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            client.send(request.clone()).await.unwrap();
            wait_for(|| !activity_summaries(&state, "goal-stopped").is_empty()).await;
            assert_eq!(state.active_ws_connections.load(Ordering::SeqCst), 1);
            drop(client);
            wait_for(|| state.active_ws_connections.load(Ordering::SeqCst) == 0).await;
            assert!(replay_receipt(&state, "stop").unwrap().is_none());
            drop(cancels);
            for rx in live {
                rx.await.unwrap();
            }
            wait_for(|| replay_receipt(&state, "stop").unwrap().is_some()).await;
        })
        .await
        .unwrap();
        let remaining = state.active_turn_cancels.lock().await;
        assert!(remaining.contains_key("finished") && remaining.contains_key("unrelated"));
        drop(remaining);
        for id in ["worker-a", "queued"] {
            assert!(!state.turn_runtime.has_queued_turns(id).await);
        }
        for n in 0..2 {
            assert_eq!(
                state
                    .turn_runtime
                    .pop_next_queued_turn("unrelated")
                    .await
                    .unwrap()
                    .turn_id,
                format!("turn-{n}")
            );
        }
        let (mut replacement, _) = connect_async(&url).await.unwrap();
        replacement.send(request).await.unwrap();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), replacement.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
        assert_eq!(
            frame["exit"]["value"],
            replay_receipt(&state, "stop").unwrap().unwrap()
        );
        assert_eq!(frame["exit"]["value"]["status"], "stopped");
        replacement.close(None).await.unwrap();
        wait_for(|| state.active_ws_connections.load(Ordering::SeqCst) == 0).await;
        server.abort();
        let _ = server.await;
        assert_eq!(activity_summaries(&state, "goal-stopped").len(), 1);
        let mut interrupted = Vec::new();
        while let Ok(event) = events.try_recv() {
            if event["type"] == "thread.turn-interrupt-requested" {
                interrupted.push(event["aggregateId"].as_str().unwrap().to_owned());
            }
        }
        interrupted.sort();
        let mut expected = vec![
            coordinator,
            "worker-a".into(),
            "worker-b".into(),
            "queued".into(),
        ];
        expected.sort();
        assert_eq!(interrupted, expected);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn restart_cancels_active_coordinator_without_settling_the_provider_turn_twice() {
        let (state, tmp) = isolated_state();
        let (coordinator, automation_id) = configured_hub(&state, &tmp).await;
        // Record the heartbeat without starting an external provider.
        simulate_heartbeat_on_store(&state.db.as_ref().unwrap().lock().unwrap(), &automation_id);
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        state
            .turn_runtime
            .register_active_turn(&state, &coordinator, "running", tx, None)
            .await;
        let mut events = state.events.orchestration.subscribe();
        let request = json!({"projectId":"hub-1","requestId":"restart-running"});
        let result = handle_restart_coordinator(&state, request.clone())
            .await
            .unwrap();
        rx.try_recv().unwrap();
        assert!(!state.turn_runtime.has_active_turn(&coordinator).await);
        let event = events.try_recv().unwrap();
        assert_eq!(event["aggregateId"], coordinator);
        assert_eq!(event["type"], "thread.session-stop-requested");
        wake::handle_orchestration_event(&std::sync::Arc::new(state.clone()), &event).await;
        assert_eq!(activity_summaries(&state, "wake-skipped").len(), 1);
        assert_eq!(
            handle_restart_coordinator(&state, request).await.unwrap(),
            result
        );
        assert_eq!(heartbeat_runs(&state, &automation_id).len(), 1);
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn restart_does_not_run_heartbeat_or_record_success_when_session_clear_fails() {
        let (state, tmp) = isolated_state();
        let (coordinator, automation) = configured_hub(&state, &tmp).await;
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_provider_session_runtime(
                &coordinator,
                "codex",
                None,
                "read-only",
                "idle",
                None,
                None,
                &now_iso(),
            )
            .unwrap();
            db.connection()
                .execute_batch(
                    "CREATE TEMP TRIGGER deny_clear BEFORE DELETE ON provider_session_runtime
                 BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END;",
                )
                .unwrap();
        }
        let result = handle(
            &state,
            "projectAgent.restartCoordinator",
            json!({"projectId":"hub-1","requestId":"failed-restart"}),
        )
        .await;
        assert!(result
            .unwrap_err()
            .message
            .contains("Failed to clear provider session"));
        assert!(heartbeat_runs(&state, &automation).is_empty());
        assert!(replay_receipt(&state, "failed-restart").unwrap().is_none());
        assert!(!activity_summaries(&state, "config-updated")
            .iter()
            .any(|s| s == "Restarted coordinator."));
        drop(state);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn scheduled_digests_debounce_a_burst_into_one_generation() {
        let (state, tmp) = isolated_state();
        configured_hub(&state, &tmp).await;
        let digest = |state: &AppState| {
            state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .get_project_agent_digest("hub-1")
                .unwrap()
        };
        let before = digest(&state);
        schedule_digest(&state, "hub-1");
        schedule_digest(&state, "hub-1");
        assert!(digest_schedule(&state).timers.contains("hub-1"));
        assert!(digest_schedule(&state).pending.contains("hub-1"));
        assert_eq!(digest(&state), before);
        // What the debounce timer runs once it fires.
        drain_digest_queue(&state, "hub-1").await;
        assert!(!digest_schedule(&state).timers.contains("hub-1"));
        assert!(!digest_schedule(&state).pending.contains("hub-1"));
        // No text generation provider in tests: the scheduled pass records a failed digest.
        let after = digest(&state).expect("scheduled digest");
        assert_ne!(Some(&after), before.as_ref());
        drop(state);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn the_health_loop_flags_silent_unstarted_and_missing_workers() {
        let (state, tmp) = isolated_state();
        let (coordinator, automation_id) = configured_hub(&state, &tmp).await;
        let old = "2020-01-01T00:00:00.000Z";
        let now = now_iso();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            simulate_heartbeat_on_store(&db, &automation_id);
            for (id, title) in [("w-silent", "Silent"), ("w-new", "New"), ("w-user", "User")] {
                db.upsert_thread(
                    id,
                    "hub-1",
                    title,
                    "{}",
                    "full-access",
                    "default",
                    None,
                    None,
                    "local",
                    &now,
                    &now,
                )
                .unwrap();
            }
            for id in ["w-silent", "w-user"] {
                db.upsert_thread_session(
                    id,
                    "running",
                    Some("codex"),
                    None,
                    "full-access",
                    Some("turn-1"),
                    None,
                    old,
                )
                .unwrap();
            }
            db.record_managed_workers(&saint_sqlite::repo_hub_work::ManagedWorkerBatch {
                project_id: "hub-1",
                coordinator_thread_id: &coordinator,
                request_id: "r",
                batch_id: "b",
                threads: &[
                    ("w-silent".into(), "Silent".into(), None),
                    ("w-new".into(), "New".into(), None),
                    ("w-user".into(), "User".into(), None),
                    ("w-gone".into(), "Gone".into(), None),
                ],
                now: old,
            })
            .unwrap()
            .unwrap();
            for (id, patch) in [
                ("w-silent", json!({ "recoveriesUsed": 2 })),
                ("w-user", json!({ "activeTurnOrigin": "user" })),
            ] {
                let mut worker = db
                    .find_project_agent_managed_worker_by_thread(id)
                    .unwrap()
                    .unwrap();
                let stamp = worker["updatedAt"].as_str().unwrap().to_string();
                for (key, value) in patch.as_object().unwrap() {
                    worker[key] = value.clone();
                }
                assert!(db
                    .save_project_agent_managed_worker_monitor(&worker, &stamp)
                    .unwrap());
            }
        }
        for id in ["w-silent", "w-user"] {
            let (tx, _rx) = tokio::sync::oneshot::channel();
            state
                .active_turn_cancels
                .lock()
                .await
                .insert(id.to_string(), tx);
        }
        let shared = std::sync::Arc::new(state.clone());
        worker_monitor::inspect_worker_health(&shared).await;
        let summaries: Vec<String> = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .list_thread_activities_json(&coordinator)
            .unwrap()
            .into_iter()
            .filter(|a| {
                a["kind"]
                    .as_str()
                    .is_some_and(|k| k.starts_with("saint.worker"))
            })
            .map(|a| a["summary"].as_str().unwrap().to_string())
            .collect();
        for expected in [
            "\u{26a0} Silent has not reported for over 10 minutes",
            "\u{2717} Silent needs you \u{2014} automatic recovery is exhausted",
            "\u{26a0} New never started \u{2014} no session or turn within 3 minutes",
            "\u{2717} New needs you \u{2014} automatic recovery is exhausted",
            "\u{2717} Gone went missing",
        ] {
            assert!(
                summaries.iter().any(|s| s == expected),
                "{expected}: {summaries:?}"
            );
        }
        assert!(
            !summaries.iter().any(|s| s.contains("User")),
            "{summaries:?}"
        );
        let workers = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .list_project_agent_managed_workers("hub-1")
            .unwrap();
        let by = |id: &str| {
            workers
                .iter()
                .find(|w| w["threadId"] == id)
                .unwrap()
                .clone()
        };
        assert_eq!(by("w-silent")["stuckKind"], "silent");
        assert_eq!(by("w-silent")["needsYou"], true);
        assert_eq!(by("w-new")["stuckKind"], "never-started");
        assert_eq!(by("w-gone")["settleOutcome"], "missing");
        assert!(by("w-user")["stuckKind"].is_null());

        // A second pass posts nothing new.
        worker_monitor::inspect_worker_health(&shared).await;
        let again = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .list_thread_activities_json(&coordinator)
            .unwrap()
            .into_iter()
            .filter(|a| {
                a["kind"]
                    .as_str()
                    .is_some_and(|k| k.starts_with("saint.worker"))
            })
            .count();
        assert_eq!(again, summaries.len());
        drop(state);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn runtime_events_keep_activity_stamps_and_tools_in_flight() {
        let (state, tmp) = isolated_state();
        let now = now_iso();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_thread_session(
                "rt-1",
                "running",
                Some("codex"),
                None,
                "full-access",
                Some("turn-1"),
                None,
                "2020-01-01T00:00:00.000Z",
            )
            .unwrap();
        }
        let shared = std::sync::Arc::new(state.clone());
        let activity = |seq: i64, kind: &str, payload: Value| {
            domain_event(
                seq,
                "thread.activity-appended",
                json!({ "threadId": "rt-1", "activity": {
                    "id": format!("a-{seq}"), "kind": kind, "turnId": "turn-1",
                    "payload": payload, "createdAt": now,
                } }),
            )
        };
        let tools = |state: &AppState| {
            state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .list_thread_tools_in_flight("rt-1")
                .unwrap()
        };
        wake::handle_orchestration_event(
            &shared,
            &activity(401, "tool.started", json!({ "toolUseId": "tu-1" })),
        )
        .await;
        let in_flight = tools(&state);
        assert_eq!(in_flight.len(), 1);
        assert_eq!(in_flight[0].0, "tu-1");
        assert_eq!(in_flight[0].1.as_deref(), Some("turn-1"));
        let session = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .get_thread_session_json("rt-1")
            .unwrap()
            .unwrap();
        assert!(session["lastActivityAt"].as_str().unwrap() > "2021");
        assert!(session["lastProgressAt"].as_str().unwrap() > "2021");
        wake::handle_orchestration_event(
            &shared,
            &activity(402, "tool.completed", json!({ "toolUseId": "tu-1" })),
        )
        .await;
        assert!(tools(&state).is_empty());
        drop(state);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn settled_workers_report_post_rows_and_roll_up_their_batch() {
        let (state, tmp) = isolated_state();
        let (coordinator, automation_id) = configured_hub(&state, &tmp).await;
        let now = now_iso();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            simulate_heartbeat_on_store(&db, &automation_id);
            for (id, title) in [("w-1", "Docs"), ("w-2", "Tests")] {
                db.upsert_thread(
                    id,
                    "hub-1",
                    title,
                    "{}",
                    "full-access",
                    "default",
                    None,
                    None,
                    "local",
                    &now,
                    &now,
                )
                .unwrap();
            }
            db.insert_thread_message(
                "w-1",
                "m-1",
                Some("t-1"),
                "assistant",
                "Docs done.",
                false,
                &now,
            )
            .unwrap();
            db.record_managed_workers(&saint_sqlite::repo_hub_work::ManagedWorkerBatch {
                project_id: "hub-1",
                coordinator_thread_id: &coordinator,
                request_id: "r",
                batch_id: "b",
                threads: &[
                    ("w-1".into(), "Docs".into(), None),
                    ("w-2".into(), "Tests".into(), None),
                ],
                now: &now,
            })
            .unwrap()
            .unwrap();
        }
        let shared = std::sync::Arc::new(state.clone());
        let event = |seq: i64, kind: &str, thread: &str| {
            domain_event(
                seq,
                kind,
                json!({ "threadId": thread, "turnId": "t-1", "status": "ready" }),
            )
        };
        let rows = |state: &AppState| -> Vec<Value> {
            state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .list_thread_activities_json(&coordinator)
                .unwrap()
                .into_iter()
                .filter(|a| {
                    a["kind"]
                        .as_str()
                        .is_some_and(|k| k.starts_with("saint.worker"))
                })
                .collect()
        };
        wake::handle_orchestration_event(&shared, &event(301, "thread.turn-diff-completed", "w-1"))
            .await;
        // A replay posts nothing new.
        wake::handle_orchestration_event(&shared, &event(301, "thread.turn-diff-completed", "w-1"))
            .await;
        let posted = rows(&state);
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert_eq!(posted[0]["kind"], "saint.worker.settled");
        assert_eq!(
            posted[0]["summary"],
            "\u{2713} Docs finished \u{2014} no result filed"
        );
        assert_eq!(posted[0]["payload"]["thread"]["outcome"], "completed");
        let report = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .read_project_agent_document("hub-1", "inbox/w-1/report.md", None)
            .unwrap()
            .unwrap();
        let content = report["document"]["content"].as_str().unwrap();
        assert!(content.contains("- Outcome: completed"), "{content}");
        assert!(
            content.ends_with("## Last reply\n\nDocs done.\n"),
            "{content}"
        );
        assert!(activity_summaries(&state, "document-written")
            .contains(&"Worker Docs reported: completed.".to_string()));

        // The second worker stops: its row and then the batch roll-up.
        wake::handle_orchestration_event(
            &shared,
            &event(302, "thread.session-stop-requested", "w-2"),
        )
        .await;
        let posted = rows(&state);
        assert_eq!(posted.len(), 3, "{posted:?}");
        assert_eq!(posted[1]["summary"], "\u{2713} Tests stopped");
        assert_eq!(posted[2]["kind"], "saint.workers.settled");
        assert_eq!(
            posted[2]["summary"],
            "All 2 threads finished: Docs \u{2713} \u{2014} no result filed, Tests \u{2713}"
        );
        let workers = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .list_project_agent_managed_workers("hub-1")
            .unwrap();
        assert_eq!(workers[0]["settleOutcome"], "completed");
        assert_eq!(workers[1]["settleOutcome"], "stopped");

        // A user turn records ownership only; a coordinator turn re-arms monitoring.
        let turn = |seq: i64, thread: &str, origin: &str| {
            domain_event(
                seq,
                "thread.turn-start-requested",
                json!({ "threadId": thread, "dispatchOrigin": origin }),
            )
        };
        wake::handle_orchestration_event(&shared, &turn(303, "w-2", "user")).await;
        wake::handle_orchestration_event(&shared, &turn(304, "w-1", "agent")).await;
        let workers = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .list_project_agent_managed_workers("hub-1")
            .unwrap();
        assert_eq!(workers[0]["activeTurnOrigin"], "coordinator");
        assert!(workers[0]["settleOutcome"].is_null());
        assert_eq!(workers[1]["activeTurnOrigin"], "user");
        assert_eq!(workers[1]["settleOutcome"], "stopped");
        drop(state);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn coordinator_checkins_are_logged_and_model_changes_run_the_heartbeat() {
        let (state, tmp) = isolated_state();
        let (coordinator, automation_id) = configured_hub(&state, &tmp).await;
        let now = now_iso();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            simulate_heartbeat_on_store(&db, &automation_id);
            db.upsert_thread_message_full(
                &coordinator,
                "m-u",
                Some("turn-c"),
                "user",
                "check in",
                false,
                None,
                None,
                None,
                "native",
                None,
                Some("automation"),
                &now,
                &now,
            )
            .unwrap();
            db.insert_thread_message(
                &coordinator,
                "m-a",
                Some("turn-c"),
                "assistant",
                "SILENT.",
                false,
                &now,
            )
            .unwrap();
            db.insert_thread_message(
                &coordinator,
                "m-u2",
                Some("turn-d"),
                "user",
                "hello",
                false,
                &now,
            )
            .unwrap();
        }
        let shared = std::sync::Arc::new(state.clone());
        let diff = |seq: i64, turn: &str| {
            domain_event(
                seq,
                "thread.turn-diff-completed",
                json!({ "threadId": coordinator, "turnId": turn, "status": "ready" }),
            )
        };
        wake::handle_orchestration_event(&shared, &diff(201, "turn-c")).await;
        wake::handle_orchestration_event(&shared, &diff(202, "turn-d")).await;
        assert_eq!(
            activity_summaries(&state, "coordinator-checkin"),
            vec!["Coordinator check-in: nothing to report.".to_string()]
        );
        assert_eq!(
            activity_summaries(&state, "wake-skipped"),
            vec!["Coordinator self-events do not wake coordination.".to_string()]
        );
        // Coordinator self-events never enter the inbox.
        assert!(state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .list_project_agent_inbox_after("hub-1", None, None, 50)
            .unwrap()
            .is_empty());

        // Same model: no run. A new coordinator model runs the heartbeat once.
        let configure = |request: &str, model: &str| {
            json!({
                "requestId": request,
                "projectId": "hub-1",
                "coordinatorName": "Coord",
                "coordinatorModelSelection": { "provider": "codex", "model": model },
            })
        };
        handle(
            &state,
            "projectAgent.configure",
            configure("req-same", "gpt-5.4"),
        )
        .await
        .unwrap();
        assert!(heartbeat_runs(&state, &automation_id).is_empty());
        handle(
            &state,
            "projectAgent.configure",
            configure("req-model", "gpt-5.5"),
        )
        .await
        .unwrap();
        let runs = heartbeat_runs(&state, &automation_id);
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0]["permissionSnapshot"]["modelSelection"]["model"],
            "gpt-5.5"
        );
    }

    #[tokio::test]
    async fn project_agent_rpc_handlers_manage_hub_tasks_docs_evidence_activity_and_threads() {
        let (state, tmp) = isolated_state();

        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let hub_dir = tmp.join("groups").join("hub-1");
        std::fs::create_dir_all(&hub_dir).unwrap();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_project(
                "hub-1",
                "group",
                "Hub One",
                hub_dir.to_str().unwrap(),
                None,
                "[]",
                false,
                None,
                &now,
                &now,
            )
            .unwrap();
            db.upsert_project(
                "repo-1",
                "project",
                "Repo One",
                tmp.to_str().unwrap(),
                None,
                "[]",
                false,
                None,
                &now,
                &now,
            )
            .unwrap();
        }

        for method in [
            "projectAgent.getOverview",
            "projectAgent.listTasks",
            "projectAgent.library.list",
        ] {
            assert!(handle(&state, method, json!({"projectId":"repo-1"}))
                .await
                .is_err());
        }
        assert!(subscribe_with_snapshot(&state, "repo-1").is_err());

        // Configure rejects non-group projects and accepts group hubs.
        let non_group = handle(
            &state,
            "projectAgent.configure",
            json!({
                "requestId": "req-bad",
                "projectId": "repo-1",
                "coordinatorModelSelection": { "provider": "codex", "model": "gpt-5.4", "options": { "reasoningEffort": "medium" } },
            }),
        )
        .await
        .expect_err("non-group rejected");
        assert!(non_group.message.contains("only available on hubs"));

        handle(
            &state,
            "projectAgent.configure",
            json!({
                "requestId": "req-cfg",
                "projectId": "hub-1",
                "coordinatorName": "Coord",
                "coordinatorModelSelection": { "provider": "codex", "model": "gpt-5.4", "options": { "reasoningEffort": "medium" } },
            }),
        )
        .await
        .expect("configure hub");

        // First configure matches the TypeScript server: heartbeat automation linked
        // (revision 2), initial digest, seeded documents, and the coordinator indexed.
        let configured = handle(
            &state,
            "projectAgent.getOverview",
            json!({ "projectId": "hub-1" }),
        )
        .await
        .expect("overview after configure");
        assert_eq!(configured["config"]["revision"], 2);
        assert_eq!(configured["config"]["pausedAutomationIds"], json!([]));
        assert_eq!(configured["coordinatorStatus"], "idle");
        assert_eq!(configured["digest"]["summary"], "Coordinator is ready.");
        assert_eq!(configured["digest"]["summarizedThreadCount"], 1);
        assert_eq!(
            configured["recentOutcomes"][0]["summary"],
            "Configured Project Coordinator."
        );
        let mut settings = crate::rpc::server_and_provider::load_settings(&state);
        settings["providers"]["codex"]["enabled"] = json!(false);
        *state.settings_cache.write().unwrap() = Some(settings);
        let mut events = state.events.project_agent.subscribe();
        let refreshed = handle(
            &state,
            "projectAgent.refreshDigest",
            json!({
                "projectId": "hub-1", "requestId": "req-refresh"
            }),
        )
        .await
        .expect("refresh digest");
        assert_eq!(refreshed["recentOutcomes"], configured["recentOutcomes"]);
        assert_eq!(refreshed["digest"]["generationState"], "failed");
        assert_eq!(refreshed["digest"]["lastError"], "Codex is disabled.");
        assert_eq!(
            refreshed["digest"]["summary"],
            configured["digest"]["summary"]
        );
        assert_eq!(events.try_recv().unwrap()["type"], "digest-upserted");
        let repeated = handle(
            &state,
            "projectAgent.refreshDigest",
            json!({"projectId":"hub-1","requestId":"repeat"}),
        )
        .await
        .unwrap();
        assert_eq!(repeated["digest"], refreshed["digest"]);
        assert!(events.try_recv().is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bin = tmp.join("digest-fixture");
            let home = tmp.join("digest-home");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(home.join("auth.json"), r#"{"OPENAI_API_KEY":"k"}"#).unwrap();
            std::fs::write(&bin, r#"#!/bin/sh
set -eu
test "$5" = read-only
test "$7" = fixture
grep -q 'Coordinator is ready.'
while [ "$1" != --output-last-message ]; do shift; done
printf '%s' '{"summary":"Updated","focusItems":[{"kind":"task","title":"Unknown","source":"missing"},{"kind":"artifact","title":"Instructions","source":"instructions.md"}]}' > "$2"
"#).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut settings = crate::rpc::server_and_provider::load_settings(&state);
            settings["providers"]["codex"] =
                json!({"enabled":true,"binaryPath":bin,"homePath":home});
            settings["textGenerationModelSelection"]["model"] = json!("fixture");
            *state.settings_cache.write().unwrap() = Some(settings);
            // Poll until the fixture has started, then mutate the snapshot while the
            // request is suspended. The old result must never be saved or published.
            let stale = handle(
                &state,
                "projectAgent.refreshDigest",
                json!({"projectId":"hub-1","requestId":"stale"}),
            );
            tokio::pin!(stale);
            tokio::select! {
                biased;
                result = &mut stale => panic!("expected provider I/O, got {result:?}"),
                _ = std::future::ready(()) => {}
            }
            state
                .db
                .as_ref()
                .unwrap()
                .try_lock()
                .unwrap()
                .append_project_agent_activity(
                    "hub-1",
                    "config-updated",
                    "user",
                    None,
                    None,
                    None,
                    None,
                    "Changed",
                )
                .unwrap();
            assert_eq!(stale.await.unwrap_err().code.as_deref(), Some("CONFLICT"));
            assert!(events.try_recv().is_err());
            let recovered = handle(
                &state,
                "projectAgent.refreshDigest",
                json!({"projectId":"hub-1","requestId":"retry"}),
            )
            .await
            .unwrap();
            let digest = &recovered["digest"];
            assert_eq!(digest["summary"], "Updated", "{digest}");
            assert!(digest["lastError"].is_null());
            assert_eq!(digest["focusItems"].as_array().unwrap().len(), 1);
            assert_eq!(digest["focusItems"][0]["artifactPath"], "instructions.md");
            assert_eq!(events.try_recv().unwrap()["type"], "digest-upserted");
        }
        *state.settings_cache.write().unwrap() = None;
        assert_eq!(
            refreshed["digest"]["coverageToSequence"],
            configured["recentOutcomes"][0]["sequence"]
        );
        let automation_id = configured["config"]["automationId"]
            .as_str()
            .expect("automationId")
            .to_string();
        let coordinator_thread_id = configured["config"]["coordinatorThreadId"]
            .as_str()
            .unwrap()
            .to_string();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            let heartbeat = db
                .get_automation_json(&automation_id)
                .unwrap()
                .expect("heartbeat");
            assert_eq!(heartbeat["mode"], "heartbeat");
            assert_eq!(heartbeat["schedule"]["type"], "project-event");
            assert_eq!(heartbeat["managedByProject"], true);
            assert_eq!(heartbeat["targetThreadId"], coordinator_thread_id.as_str());
            assert_eq!(heartbeat["prompt"], playbook::PROJECT_BOT_HEARTBEAT_PROMPT);
            let thread = db
                .get_thread_json(&coordinator_thread_id)
                .unwrap()
                .expect("coordinator thread");
            assert_eq!(thread["runtimeMode"], "approval-required");
            // thread.created then the assistant welcome, as the TypeScript server records them.
            let events: Vec<(String, Value)> = db
                .list_orchestration_events_by_stream("thread", &coordinator_thread_id)
                .unwrap()
                .into_iter()
                .map(|row| {
                    (
                        row.event_type,
                        serde_json::from_str(&row.payload_json).unwrap(),
                    )
                })
                .collect();
            assert_eq!(events[0].0, "thread.created");
            let greeting = events
                .iter()
                .find(|(t, _)| t == "thread.message-sent")
                .expect("greeting event");
            assert_eq!(greeting.1["role"], "assistant");
            assert_eq!(greeting.1["source"], "native");
            assert_eq!(
                greeting.1["messageId"],
                coordinator_welcome_message_id(&coordinator_thread_id).as_str()
            );
            assert!(greeting.1["text"]
                .as_str()
                .unwrap()
                .contains("welcome to your new hub"));
        }
        for action in ["retry", "stop"] {
            let err=handle(&state,"projectAgent.resolveWorker",json!({"requestId":format!("missing-{action}"),"projectId":"hub-1","threadId":"unmanaged","action":action})).await.unwrap_err();
            assert_eq!(err.message, "Managed worker not found.");
        }
        let seeded = handle(
            &state,
            "projectAgent.listDocuments",
            json!({ "projectId": "hub-1" }),
        )
        .await
        .expect("listDocuments after configure");
        let seeded_paths: Vec<&str> = seeded["documents"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| d["logicalPath"].as_str())
            .collect();
        assert_eq!(
            seeded_paths,
            vec![
                "archived.md",
                "artifacts/index.md",
                "decisions.md",
                "docs/project-bot.md",
                "instructions.md",
                "internal/manifest.json",
                "memory/MEMORY.md",
                "notes.md",
                "overview.md"
            ]
        );
        assert!(state
            .config
            .state_dir
            .join("project-context")
            .join("hub-1")
            .join("docs")
            .join("project-bot.md")
            .is_file());

        // Re-saving settings is an update: no second automation, no reseed.
        let resaved = handle(
            &state,
            "projectAgent.configure",
            json!({
                "requestId": "req-cfg-2",
                "projectId": "hub-1",
                "coordinatorModelSelection": { "provider": "codex", "model": "gpt-5.4", "options": { "reasoningEffort": "medium" } },
            }),
        )
        .await
        .expect("reconfigure hub");
        assert_eq!(resaved["config"]["revision"], 3);
        assert_eq!(resaved["config"]["automationId"], automation_id.as_str());
        assert_eq!(
            resaved["recentOutcomes"][0]["summary"],
            "Updated Project Coordinator settings."
        );
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            assert_eq!(
                db.list_automations_full(Some("hub-1"), false)
                    .unwrap()
                    .len(),
                1
            );
        }

        let goal = handle(
            &state,
            "projectAgent.startGoal",
            json!({ "requestId": "req-g1", "projectId": "hub-1", "objective": "Ship v1" }),
        )
        .await
        .expect("startGoal");
        let goal_id = goal["id"].as_str().unwrap();
        let with_goal = handle(
            &state,
            "projectAgent.getOverview",
            json!({ "projectId": "hub-1" }),
        )
        .await
        .expect("overview with goal");
        assert_eq!(with_goal["coordinatorStatus"], "running");

        let task = handle(
            &state,
            "projectAgent.createTask",
            json!({ "requestId": "req-t1", "projectId": "hub-1", "goalId": goal_id, "title": "Write tests" }),
        )
        .await
        .expect("createTask");
        let task_id = task["id"].as_str().unwrap();

        let tasks = handle(
            &state,
            "projectAgent.listTasks",
            json!({ "projectId": "hub-1" }),
        )
        .await
        .expect("listTasks");
        assert_eq!(tasks["tasks"].as_array().unwrap().len(), 1);

        let ev = handle(
            &state,
            "projectAgent.listEvidence",
            json!({ "projectId": "hub-1", "taskId": task_id }),
        )
        .await
        .expect("listEvidence");
        assert!(ev["evidence"].is_array());

        handle(
            &state,
            "projectAgent.writeDocument",
            json!({ "requestId": "req-d1", "projectId": "hub-1", "logicalPath": "notes.md", "content": "hello" }),
        )
        .await
        .expect("writeDocument");
        let notes = handle(
            &state,
            "projectAgent.readDocument",
            json!({ "projectId": "hub-1", "logicalPath": "notes.md" }),
        )
        .await
        .expect("readDocument");
        assert_eq!(notes["head"]["revision"], 2);
        assert_eq!(notes["history"].as_array().unwrap().len(), 2);

        let docs = handle(
            &state,
            "projectAgent.listDocuments",
            json!({ "projectId": "hub-1" }),
        )
        .await
        .expect("listDocuments");
        assert!(docs["documents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["logicalPath"] == "notes.md"));

        let activity = handle(
            &state,
            "projectAgent.listActivity",
            json!({ "projectId": "hub-1" }),
        )
        .await
        .expect("listActivity");
        assert!(!activity["activity"].as_array().unwrap().is_empty());

        let threads = handle(
            &state,
            "projectAgent.listThreadIndex",
            json!({ "projectId": "hub-1" }),
        )
        .await
        .expect("listThreadIndex");
        assert_eq!(threads["threads"].as_array().unwrap().len(), 1);
        assert_eq!(threads["threads"][0]["summaryStatus"], "covered");

        let (cancel, mut cancelled) = tokio::sync::oneshot::channel();
        state
            .active_turn_cancels
            .lock()
            .await
            .insert(coordinator_thread_id.to_owned(), cancel);
        let stop =
            json!({"projectId":"hub-1","goalId":goal_id,"requestId":"stop","expectedRevision":1});
        let stopped = handle(&state, "projectAgent.stopGoal", stop.clone())
            .await
            .unwrap();
        cancelled.try_recv().unwrap();
        assert_eq!(stopped["status"], "stopped");
        assert_eq!(
            handle(&state, "projectAgent.stopGoal", stop).await.unwrap(),
            stopped
        );
        for method in ["projectAgent.resumeGoal", "projectAgent.pauseGoal"] {
            let error = handle(&state,method,json!({"projectId":"hub-1","goalId":goal_id,"requestId":method,"expectedRevision":2})).await.unwrap_err();
            assert_eq!(error.code.as_deref(), Some("INVALID_INPUT"));
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
