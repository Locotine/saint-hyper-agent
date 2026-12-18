//! Project Agent / Group Coordinator RPC service (`projectAgent.*` and `projectAgent.library.*`).
//!
//! Backed by SQLite (`saint-sqlite::repo_project_agent`) and the git-versioned
//! library store (`crate::project_agent_library`). Every mutation validates inputs,
//! honors idempotency receipts (`requestId`), persists durably, and publishes
//! typed `ProjectAgentStreamEvent` messages on `EventBus::project_agent`.

use std::path::PathBuf;

use chrono::Utc;
use saint_sqlite::repo_project_agent::{
    ProjectAgentConfigFullParams, default_project_agent_limits_json,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::project_agent_library as lib;
use crate::rpc_ws::RpcError;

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

fn build_overview(state: &AppState, project_id: &str) -> Result<Value, RpcError> {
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
        .list_project_agent_activity(project_id, None, 10)
        .map_err(|e| RpcError::new(e.to_string()))?;
    let workers = guard
        .list_project_agent_managed_workers(project_id)
        .map_err(|e| RpcError::new(e.to_string()))?;
    let hub_work_items = guard
        .list_project_agent_work_items(project_id)
        .map_err(|e| RpcError::new(e.to_string()))?;

    let (configured, config_val, coordinator_status) = match cfg {
        Some(ref c) => (true, c.to_contract_json(), c.coordinator_status()),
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

/// Builds the initial `snapshot` event for `projectAgent.subscribe`.
pub fn initial_snapshot_event(state: &AppState, project_id: &str) -> Result<Value, RpcError> {
    let overview = build_overview(state, project_id)?;
    Ok(json!({
        "type": "snapshot",
        "overview": overview,
    }))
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
        .ok_or_else(|| RpcError::with_code(format!("Project '{project_id}' was not found."), "NOT_FOUND"))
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
            let _ = guard.put_project_agent_receipt(request_id, project_id, operation, result);
        }
    }
}

/// Dispatches all `projectAgent.*` and `projectAgent.library.*` RPC methods.
pub async fn handle(state: &AppState, method: &str, params: Value) -> Result<Value, RpcError> {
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
        "projectAgent.pause" => handle_pause(state, params, true),
        "projectAgent.resume" => handle_pause(state, params, false),
        "projectAgent.archive" => handle_archive(state, params, true),
        "projectAgent.unarchive" => handle_archive(state, params, false),
        "projectAgent.restartCoordinator" => handle_restart_coordinator(state, params),

        // Goals
        "projectAgent.startGoal" => handle_start_goal(state, params),
        "projectAgent.updateGoal" => handle_update_goal(state, params),
        "projectAgent.pauseGoal" => handle_goal_status(state, params, "paused", "goal-paused"),
        "projectAgent.resumeGoal" => handle_goal_status(state, params, "active", "goal-resumed"),
        "projectAgent.stopGoal" => handle_goal_status(state, params, "stopped", "goal-stopped"),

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
            let db = state
                .db
                .as_ref()
                .ok_or_else(|| RpcError::new("Database unavailable"))?;
            let guard = db
                .lock()
                .map_err(|_| RpcError::new("Database lock poisoned"))?;
            guard
                .read_project_agent_document(project_id, logical_path, revision)
                .map_err(|e| RpcError::new(e.to_string()))?
                .ok_or_else(|| {
                    RpcError::with_code(
                        format!("Document '{logical_path}' was not found."),
                        "NOT_FOUND",
                    )
                })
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
        "projectAgent.backfillSummaries" => handle_backfill_summaries(state, params),
        "projectAgent.refreshDigest" => handle_refresh_digest(state, params),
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
    let project = require_project_exists(state, project_id)?;
    if project["kind"].as_str() != Some("group") {
        return Err(RpcError::with_code(
            "The coordinator is only available on hubs.",
            "INVALID_INPUT",
        ));
    }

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
    let coordinator_thread_id = existing_cfg
        .as_ref()
        .map(|c| c.coordinator_thread_id.clone())
        .unwrap_or_else(|| format!("coord-{}", Uuid::new_v4()));

    let limits_json = match params.get("limits").filter(|v| v.is_object()) {
        Some(v) => serde_json::to_string(v).unwrap_or_else(|_| default_project_agent_limits_json().to_string()),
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
        _ => existing_cfg
            .as_ref()
            .and_then(|c| c.coordinator_provider_options.as_ref().map(Value::to_string)),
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
        _ => existing_cfg.as_ref().and_then(|c| c.coordinator_icon.clone()),
    };
    let coordinator_color = match params.get("coordinatorColor") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Null) => None,
        _ => existing_cfg.as_ref().and_then(|c| c.coordinator_color.clone()),
    };
    let auto_memory_enabled = params
        .get("autoMemoryEnabled")
        .and_then(Value::as_bool)
        .or_else(|| existing_cfg.as_ref().map(|c| c.auto_memory_enabled))
        .unwrap_or(false);
    let library_path = match params.get("libraryPath") {
        Some(Value::String(s)) if !s.trim().is_empty() => {
            let candidate = lib::resolve_library_root(&state.config.state_dir, project_id, Some(s))?;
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
        _ => existing_cfg.as_ref().and_then(|c| c.library_remote_url.clone()),
    };
    let library_push_on_change = params
        .get("libraryPushOnChange")
        .and_then(Value::as_bool)
        .or_else(|| existing_cfg.as_ref().map(|c| c.library_push_on_change))
        .unwrap_or(false);
    let expected_revision = params.get("expectedRevision").and_then(Value::as_i64);
    let imported_instructions = params.get("importedInstructions").and_then(Value::as_str);

    let cfg_row = {
        let db = state
            .db
            .as_ref()
            .ok_or_else(|| RpcError::new("Database unavailable"))?;
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        if existing_cfg.is_none() {
            let now = now_iso();
            let _ = guard.upsert_thread(
                &coordinator_thread_id,
                project_id,
                &coordinator_name,
                &model_selection_json,
                "full-access",
                "default",
                None,
                None,
                "local",
                &now,
                &now,
            );
        }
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
                    enabled: existing_cfg.as_ref().map(|c| c.enabled).unwrap_or(true),
                    automation_id: existing_cfg.as_ref().and_then(|c| c.automation_id.clone()),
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

        // Seed instructions.md on first configure (or if importedInstructions supplied).
        let has_instructions = guard
            .get_project_agent_document_head(project_id, "instructions.md")
            .map_err(|e| RpcError::new(e.to_string()))?
            .is_some();
        if let Some(imported) = imported_instructions {
            let _ = guard.write_project_agent_document(
                project_id,
                "instructions.md",
                None,
                imported,
                "user",
                None,
                &json!([]),
                None,
            );
        } else if !has_instructions {
            let _ = guard.write_project_agent_document(
                project_id,
                "instructions.md",
                Some(0),
                "# Instructions\n",
                "system",
                None,
                &json!([]),
                None,
            );
        }
        let act = guard
            .append_project_agent_activity(
                project_id,
                "config-updated",
                "user",
                None,
                None,
                None,
                None,
                &format!("Updated project coordinator ({coordinator_name})."),
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(state, json!({ "type": "config-upserted", "config": cfg.to_contract_json() }));
        publish_event(state, json!({ "type": "activity-appended", "activity": act }));
        cfg
    };
    let _ = cfg_row;
    let overview = build_overview(state, project_id)?;
    save_receipt(state, request_id, project_id, "configure", &overview);
    Ok(overview)
}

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

    let root_lock = state.library_locks.project_root_lock(project_id).await;
    let _root_guard = root_lock.lock().await;

    let (library_left, workspace_left) = {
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
        if require_empty {
            let (tasks, _) = guard
                .list_project_agent_tasks(project_id, None, None, 1, true)
                .map_err(|e| RpcError::new(e.to_string()))?;
            if !tasks.is_empty() {
                return Err(RpcError::with_code(
                    "Hub is not empty and cannot be discarded.",
                    "CONFLICT",
                ));
            }
        }
        let custom_lib = cfg.as_ref().and_then(|c| c.library_path.clone());
        let lib_root = lib::resolve_library_root(
            &state.config.state_dir,
            project_id,
            custom_lib.as_deref(),
        )?;
        let library_left = if custom_lib.is_some() && lib_root.exists() {
            Some(lib_root.to_string_lossy().into_owned())
        } else {
            let _ = std::fs::remove_dir_all(&lib_root);
            None
        };
        guard
            .purge_project_agent_rows(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?;
        if project["kind"].as_str() == Some("group") {
            let _ = guard.soft_delete_project(project_id);
        }
        (library_left, Option::<String>::None)
    };

    let result = json!({
        "deletedProjectId": project_id,
        "libraryLeftOnDiskPath": library_left,
        "workspaceLeftOnDiskPath": workspace_left,
    });
    save_receipt(state, request_id, project_id, "delete", &result);
    Ok(result)
}

fn handle_link_project(state: &AppState, params: Value, link: bool) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    let linked_project_id = req_str(&params, "linkedProjectId")?;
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
    if link {
        let _ = require_project_exists(state, linked_project_id)?;
    }
    {
        let db = state
            .db
            .as_ref()
            .ok_or_else(|| RpcError::new("Database unavailable"))?;
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        if link {
            guard
                .link_project_agent_project(project_id, linked_project_id)
                .map_err(|e| RpcError::new(e.to_string()))?;
        } else {
            guard
                .unlink_project_agent_project(project_id, linked_project_id)
                .map_err(|e| RpcError::new(e.to_string()))?;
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

fn handle_pause(state: &AppState, params: Value, pause: bool) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    {
        let db = state
            .db
            .as_ref()
            .ok_or_else(|| RpcError::new("Database unavailable"))?;
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        let cfg = guard
            .set_project_agent_paused(project_id, pause)
            .map_err(|e| RpcError::new(e.to_string()))?
            .ok_or_else(|| {
                RpcError::with_code("Project coordinator is not configured.", "NOT_FOUND")
            })?;
        publish_event(
            state,
            json!({ "type": "config-upserted", "config": cfg.to_contract_json() }),
        );
    }
    let overview = build_overview(state, project_id)?;
    save_receipt(
        state,
        request_id,
        project_id,
        if pause { "pause" } else { "resume" },
        &overview,
    );
    Ok(overview)
}

fn handle_archive(state: &AppState, params: Value, archive: bool) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    {
        let db = state
            .db
            .as_ref()
            .ok_or_else(|| RpcError::new("Database unavailable"))?;
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        let cfg = guard
            .set_project_agent_archived(project_id, archive)
            .map_err(|e| RpcError::new(e.to_string()))?
            .ok_or_else(|| {
                RpcError::with_code("Project coordinator is not configured.", "NOT_FOUND")
            })?;
        publish_event(
            state,
            json!({ "type": "config-upserted", "config": cfg.to_contract_json() }),
        );
    }
    let overview = build_overview(state, project_id)?;
    save_receipt(
        state,
        request_id,
        project_id,
        if archive { "archive" } else { "unarchive" },
        &overview,
    );
    Ok(overview)
}

fn handle_restart_coordinator(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    {
        let db = state
            .db
            .as_ref()
            .ok_or_else(|| RpcError::new("Database unavailable"))?;
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        let existing = guard
            .get_project_agent_config_row(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .ok_or_else(|| {
                RpcError::with_code("Project coordinator is not configured.", "NOT_FOUND")
            })?;
        let new_thread_id = format!("coord-{}", Uuid::new_v4());
        let now = now_iso();
        let _ = guard.upsert_thread(
            &new_thread_id,
            project_id,
            &existing.coordinator_name,
            &existing.coordinator_model_selection.to_string(),
            "full-access",
            "default",
            None,
            None,
            "local",
            &now,
            &now,
        );
        let cfg = guard
            .replace_project_agent_coordinator_thread(project_id, &new_thread_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .ok_or_else(|| RpcError::new("Failed to restart coordinator."))?;
        publish_event(
            state,
            json!({ "type": "config-upserted", "config": cfg.to_contract_json() }),
        );
    }
    let overview = build_overview(state, project_id)?;
    save_receipt(state, request_id, project_id, "restartCoordinator", &overview);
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
        publish_event(state, json!({ "type": "activity-appended", "activity": act }));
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
                "Updated project goal.",
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(state, json!({ "type": "goal-upserted", "goal": goal }));
        publish_event(state, json!({ "type": "activity-appended", "activity": act }));
        goal
    };
    save_receipt(state, request_id, project_id, "updateGoal", &goal);
    Ok(goal)
}

fn handle_goal_status(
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
                &format!("Goal transitioned to {status}."),
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(state, json!({ "type": "goal-upserted", "goal": goal }));
        publish_event(state, json!({ "type": "activity-appended", "activity": act }));
        goal
    };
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
        publish_event(state, json!({ "type": "activity-appended", "activity": act }));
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
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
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
    let deps_vec: Option<Vec<String>> = params.get("dependsOnTaskIds").and_then(Value::as_array).map(|arr| {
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
                &format!("Updated task: {}", task["title"].as_str().unwrap_or(task_id)),
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(state, json!({ "type": "task-upserted", "task": task }));
        publish_event(state, json!({ "type": "activity-appended", "activity": act }));
        task
    };
    save_receipt(state, request_id, project_id, "updateTask", &task);
    Ok(task)
}

fn handle_write_document(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
    let raw_path = req_str(&params, "logicalPath")?;
    let logical_path = lib::normalize_library_relative_path(raw_path)?;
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
    if let Some(prev) = replay_receipt(state, request_id)? {
        return Ok(prev);
    }
    let expected_revision = params.get("expectedRevision").and_then(Value::as_i64);
    let sources = params
        .get("sources")
        .cloned()
        .unwrap_or_else(|| json!([]));

    // Materialize to `<stateDir>/project-context/<projectId>/<logicalPath>`.
    let disk_path = state
        .config
        .state_dir
        .join("project-context")
        .join(project_id)
        .join(&logical_path);
    if let Some(parent) = disk_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&disk_path, content);

    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let doc = {
        let guard = db
            .lock()
            .map_err(|_| RpcError::new("Database lock poisoned"))?;
        let (doc, head) = guard
            .write_project_agent_document(
                project_id,
                &logical_path,
                expected_revision,
                content,
                "user",
                None,
                &sources,
                None,
            )
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|msg| RpcError::with_code(msg, "CONFLICT"))?;
        let act = guard
            .append_project_agent_activity(
                project_id,
                "document-written",
                "user",
                None,
                None,
                None,
                Some(&json!({ "path": logical_path })),
                &format!("Updated {logical_path}"),
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(state, json!({ "type": "document-head-updated", "head": head }));
        publish_event(state, json!({ "type": "activity-appended", "activity": act }));
        doc
    };
    save_receipt(state, request_id, project_id, "writeDocument", &doc);
    Ok(doc)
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
                std::fs::create_dir_all(parent)
                    .map_err(|e| RpcError::new(format!("Failed creating export parent dir: {e}")))?;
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
    Ok(entry)
}

fn handle_backfill_summaries(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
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
        let coord_tid = guard
            .get_project_agent_config_row(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .map(|c| c.coordinator_thread_id);
        let upserted = guard
            .backfill_project_agent_thread_index(project_id, coord_tid.as_deref())
            .map_err(|e| RpcError::new(e.to_string()))?;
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
        let digest = guard
            .refresh_project_agent_digest(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(state, json!({ "type": "digest-upserted", "digest": digest }));
    }
    let overview = build_overview(state, project_id)?;
    save_receipt(state, request_id, project_id, "backfillSummaries", &overview);
    Ok(overview)
}

fn handle_refresh_digest(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let request_id = req_str(&params, "requestId")?;
    let project_id = req_str(&params, "projectId")?;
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
        let digest = guard
            .refresh_project_agent_digest(project_id)
            .map_err(|e| RpcError::new(e.to_string()))?;
        let act = guard
            .append_project_agent_activity(
                project_id,
                "digest-updated",
                "system",
                None,
                None,
                None,
                None,
                "Refreshed project digest.",
            )
            .map_err(|e| RpcError::new(e.to_string()))?;
        publish_event(state, json!({ "type": "digest-upserted", "digest": digest }));
        publish_event(state, json!({ "type": "activity-appended", "activity": act }));
    }
    let overview = build_overview(state, project_id)?;
    save_receipt(state, request_id, project_id, "refreshDigest", &overview);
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
        guard
            .resolve_project_agent_managed_worker(project_id, thread_id, action)
            .map_err(|e| RpcError::new(e.to_string()))?
    };
    let result = json!({ "resolved": resolved });
    save_receipt(state, request_id, project_id, "resolveWorker", &result);
    Ok(result)
}

// ---------------------------------------------------------------------------
// projectAgent.library.*
// ---------------------------------------------------------------------------

async fn handle_library_list(state: &AppState, params: Value) -> Result<Value, RpcError> {
    let project_id = req_str(&params, "projectId")?;
    let relative_path = opt_str(&params, "relativePath");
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

    #[tokio::test]
    async fn project_agent_rpc_handlers_manage_hub_tasks_docs_evidence_activity_and_threads() {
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
        cfg.upstream_url = None;
        let state = AppState::from_config(cfg);

        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let hub_dir = tmp.join("groups").join("hub-1");
        std::fs::create_dir_all(&hub_dir).unwrap();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_project("hub-1", "group", "Hub One", hub_dir.to_str().unwrap(), None, "[]", false, None, &now, &now)
                .unwrap();
            db.upsert_project("repo-1", "project", "Repo One", tmp.to_str().unwrap(), None, "[]", false, None, &now, &now)
                .unwrap();
        }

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

        let goal = handle(
            &state,
            "projectAgent.startGoal",
            json!({ "requestId": "req-g1", "projectId": "hub-1", "objective": "Ship v1" }),
        )
        .await
        .expect("startGoal");
        let goal_id = goal["id"].as_str().unwrap();

        let task = handle(
            &state,
            "projectAgent.createTask",
            json!({ "requestId": "req-t1", "projectId": "hub-1", "goalId": goal_id, "title": "Write tests" }),
        )
        .await
        .expect("createTask");
        let task_id = task["id"].as_str().unwrap();

        let tasks = handle(&state, "projectAgent.listTasks", json!({ "projectId": "hub-1" }))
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

        let docs = handle(&state, "projectAgent.listDocuments", json!({ "projectId": "hub-1" }))
            .await
            .expect("listDocuments");
        assert!(docs["documents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["logicalPath"] == "notes.md"));

        let activity = handle(&state, "projectAgent.listActivity", json!({ "projectId": "hub-1" }))
            .await
            .expect("listActivity");
        assert!(!activity["activity"].as_array().unwrap().is_empty());

        let threads = handle(&state, "projectAgent.listThreadIndex", json!({ "projectId": "hub-1" }))
            .await
            .expect("listThreadIndex");
        assert!(threads["threads"].is_array());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
