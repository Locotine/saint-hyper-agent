//! SQLite repositories for automations, ledger handles/export, flows, external MCP,
//! pull-request auto-fix, command receipts, and thread diagnostics.

#![allow(clippy::too_many_arguments)]

use std::io::{Read, Write};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::repo::{now_iso, sha256_hex};
use crate::{SqliteStore, SqliteStoreError};

// ---------------------------------------------------------------------------
// Command receipts & thread title tracking
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandReceiptRow {
    pub command_id: String,
    pub aggregate_kind: String,
    pub aggregate_id: String,
    pub accepted_at: String,
    pub result_sequence: i64,
    pub status: String,
    pub error: Option<String>,
}

impl SqliteStore {
    pub fn get_command_receipt(
        &self,
        command_id: &str,
    ) -> Result<Option<CommandReceiptRow>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT command_id, aggregate_kind, aggregate_id, accepted_at, result_sequence, status, error
                 FROM orchestration_command_receipts WHERE command_id = ?1",
                params![command_id],
                |r| {
                    Ok(CommandReceiptRow {
                        command_id: r.get(0)?,
                        aggregate_kind: r.get(1)?,
                        aggregate_id: r.get(2)?,
                        accepted_at: r.get(3)?,
                        result_sequence: r.get(4)?,
                        status: r.get(5)?,
                        error: r.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn insert_command_receipt(
        &self,
        command_id: &str,
        aggregate_kind: &str,
        aggregate_id: &str,
        result_sequence: i64,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), SqliteStoreError> {
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO orchestration_command_receipts (
               command_id, aggregate_kind, aggregate_id, accepted_at, result_sequence, status, error
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(command_id) DO NOTHING",
            params![
                command_id,
                aggregate_kind,
                aggregate_id,
                now,
                result_sequence,
                status,
                error
            ],
        )?;
        Ok(())
    }

    /// Returns the latest orchestration sequence touching a thread (0 if none).
    pub fn get_thread_high_water_sequence(&self, thread_id: &str) -> Result<i64, SqliteStoreError> {
        let seq: Option<i64> = self
            .conn
            .query_row(
                "SELECT MAX(sequence) FROM orchestration_events WHERE aggregate_kind = 'thread' AND stream_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(seq.unwrap_or(0))
    }

    /// Updates a thread's title only if it still exists and is not deleted.
    pub fn update_thread_title_if_live(
        &self,
        thread_id: &str,
        title: &str,
    ) -> Result<bool, SqliteStoreError> {
        let now = now_iso();
        let changed = self.conn.execute(
            "UPDATE projection_threads SET title = ?1, updated_at = ?2 WHERE thread_id = ?3 AND deleted_at IS NULL",
            params![title, now, thread_id],
        )?;
        Ok(changed > 0)
    }
}

// ---------------------------------------------------------------------------
// Automations (full contract parity)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct AutomationCreateParams {
    pub automation_id: String,
    pub project_id: String,
    pub source_thread_id: Option<String>,
    pub name: String,
    pub prompt: String,
    pub schedule_json: String,
    pub enabled: bool,
    pub next_run_at: Option<String>,
    pub model_selection_json: String,
    pub provider_options_json: Option<String>,
    pub runtime_mode: String,
    pub interaction_mode: String,
    pub worktree_mode: String,
    pub mode: String,
    pub target_thread_id: Option<String>,
    pub proposal_state: Option<String>,
    pub notification_policy: String,
    pub heartbeat_cooldown_seconds: i64,
    pub max_iterations: Option<i64>,
    pub stop_after_consecutive_failures: Option<i64>,
    pub completion_policy_json: String,
    pub minimum_interval_seconds: i64,
    pub max_runtime_seconds: Option<i64>,
    pub retry_policy_json: String,
    pub misfire_policy: String,
    pub acknowledged_risks_json: String,
    pub managed_by_project: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AutomationUpdateParams {
    pub project_id: Option<String>,
    pub source_thread_id: Option<Option<String>>,
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub schedule_json: Option<String>,
    pub enabled: Option<bool>,
    pub next_run_at: Option<Option<String>>,
    pub model_selection_json: Option<String>,
    pub provider_options_json: Option<Option<String>>,
    pub runtime_mode: Option<String>,
    pub interaction_mode: Option<String>,
    pub worktree_mode: Option<String>,
    pub mode: Option<String>,
    pub target_thread_id: Option<Option<String>>,
    pub proposal_state: Option<Option<String>>,
    pub notification_policy: Option<String>,
    pub heartbeat_cooldown_seconds: Option<i64>,
    pub max_iterations: Option<Option<i64>>,
    pub stop_after_consecutive_failures: Option<Option<i64>>,
    pub completion_policy_json: Option<String>,
    pub minimum_interval_seconds: Option<i64>,
    pub max_runtime_seconds: Option<Option<i64>>,
    pub retry_policy_json: Option<String>,
    pub misfire_policy: Option<String>,
    pub acknowledged_risks_json: Option<String>,
}

fn decode_automation_definition_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let id: String = r.get(0)?;
    let project_id: String = r.get(1)?;
    let source_thread_id: Option<String> = r.get(2)?;
    let name: String = r.get(3)?;
    let prompt: String = r.get(4)?;
    let schedule_raw: String = r.get(5)?;
    let enabled: bool = r.get::<_, i64>(6)? != 0;
    let next_run_at: Option<String> = r.get(7)?;
    let model_selection_raw: String = r.get(8)?;
    let provider_options_raw: Option<String> = r.get(9)?;
    let runtime_mode: String = r.get(10)?;
    let interaction_mode: String = r.get(11)?;
    let worktree_mode: String = r.get(12)?;
    let mode: String = r.get(13)?;
    let target_thread_id: Option<String> = r.get(14)?;
    let max_iterations: Option<i64> = r.get(15)?;
    let completion_policy_raw: String = r.get(16)?;
    let completion_policy_version: i64 = r.get(17)?;
    let completion_policy_updated_at: Option<String> = r.get(18)?;
    let minimum_interval_seconds: i64 = r.get(19)?;
    let max_runtime_seconds: Option<i64> = r.get(20)?;
    let retry_policy_raw: String = r.get(21)?;
    let misfire_policy: String = r.get(22)?;
    let acknowledged_risks_raw: String = r.get(23)?;
    let iteration_count: i64 = r.get(24)?;
    let created_at: String = r.get(25)?;
    let updated_at: String = r.get(26)?;
    let archived_at: Option<String> = r.get(27)?;
    let proposal_state: Option<String> = r.get(28)?;
    let heartbeat_cooldown_seconds: i64 = r.get(29)?;
    let notification_policy: Option<String> = r.get(30)?;
    let stop_after_consecutive_failures: Option<i64> = r.get(31)?;
    let consecutive_failure_count: i64 = r.get(32)?;
    let disabled_reason: Option<String> = r.get(33)?;
    let disabled_at: Option<String> = r.get(34)?;
    let managed_by_project: bool = r.get::<_, i64>(35)? != 0;

    let schedule = serde_json::from_str::<Value>(&schedule_raw)
        .ok()
        .filter(|v| v.get("type").is_some())
        .unwrap_or_else(|| json!({ "type": "manual" }));
    let model_selection = serde_json::from_str::<Value>(&model_selection_raw)
        .unwrap_or_else(|_| json!({ "provider": "codex", "model": "gpt-5.4" }));
    let retry_policy = serde_json::from_str::<Value>(&retry_policy_raw)
        .ok()
        .filter(|v| v.get("type").is_some())
        .unwrap_or_else(|| json!({ "type": "none" }));
    let completion_policy = serde_json::from_str::<Value>(&completion_policy_raw)
        .ok()
        .filter(|v| v.get("type").is_some())
        .unwrap_or_else(|| json!({ "type": "none" }));
    let acknowledged_risks = serde_json::from_str::<Value>(&acknowledged_risks_raw)
        .ok()
        .filter(|v| v.is_array())
        .unwrap_or_else(|| json!([]));
    let misfire = match misfire_policy.as_str() {
        "skip" | "coalesce" | "run-latest" => misfire_policy,
        _ => "coalesce".to_string(),
    };

    let mut obj = json!({
        "id": id,
        "projectId": project_id,
        "sourceThreadId": source_thread_id,
        "name": name,
        "prompt": prompt,
        "schedule": schedule,
        "enabled": enabled,
        "nextRunAt": next_run_at,
        "modelSelection": model_selection,
        "runtimeMode": runtime_mode,
        "interactionMode": interaction_mode,
        "worktreeMode": worktree_mode,
        "mode": mode,
        "targetThreadId": target_thread_id,
        "proposalState": proposal_state,
        "notificationPolicy": notification_policy.unwrap_or_else(|| "all".to_string()),
        "heartbeatCooldownSeconds": heartbeat_cooldown_seconds.max(0),
        "maxIterations": max_iterations,
        "stopAfterConsecutiveFailures": stop_after_consecutive_failures,
        "consecutiveFailureCount": consecutive_failure_count.max(0),
        "disabledReason": disabled_reason,
        "disabledAt": disabled_at,
        "completionPolicy": completion_policy,
        "completionPolicyVersion": completion_policy_version.max(0),
        "completionPolicyUpdatedAt": completion_policy_updated_at.unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string()),
        "minimumIntervalSeconds": minimum_interval_seconds.max(1),
        "maxRuntimeSeconds": max_runtime_seconds,
        "retryPolicy": retry_policy,
        "misfirePolicy": misfire,
        "acknowledgedRisks": acknowledged_risks,
        "iterationCount": iteration_count.max(0),
        "managedByProject": managed_by_project,
        "createdAt": created_at,
        "updatedAt": updated_at,
        "archivedAt": archived_at,
    });
    if let Some(raw) = provider_options_raw {
        if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
            if parsed.is_object() {
                obj["providerOptions"] = parsed;
            }
        }
    }
    Ok(obj)
}

const AUTOMATION_DEF_SELECT: &str = "SELECT
    automation_id, project_id, source_thread_id, name, prompt, schedule_json, enabled, next_run_at,
    model_selection_json, provider_options_json, runtime_mode, interaction_mode, worktree_mode,
    mode, target_thread_id, max_iterations, completion_policy_json, completion_policy_version,
    completion_policy_updated_at, minimum_interval_seconds, max_runtime_seconds, retry_policy_json,
    misfire_policy, acknowledged_risks_json, iteration_count, created_at, updated_at, archived_at,
    proposal_state, heartbeat_cooldown_seconds, notification_policy, stop_after_consecutive_failures,
    consecutive_failure_count, disabled_reason, disabled_at, managed_by_project
 FROM automation_definitions";

fn decode_automation_run_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let id: String = r.get(0)?;
    let automation_id: String = r.get(1)?;
    let project_id: String = r.get(2)?;
    let thread_id: Option<String> = r.get(3)?;
    let turn_id: Option<String> = r.get(4)?;
    let trigger_type: String = r.get(5)?;
    let status: String = r.get(6)?;
    let scheduled_for: String = r.get(7)?;
    let claimed_by: Option<String> = r.get(8)?;
    let claimed_at: Option<String> = r.get(9)?;
    let lease_expires_at: Option<String> = r.get(10)?;
    let started_at: Option<String> = r.get(11)?;
    let finished_at: Option<String> = r.get(12)?;
    let thread_create_command_id: Option<String> = r.get(13)?;
    let turn_start_command_id: Option<String> = r.get(14)?;
    let message_id: Option<String> = r.get(15)?;
    let error: Option<String> = r.get(16)?;
    let result_raw: Option<String> = r.get(17)?;
    let perm_raw: String = r.get(18)?;
    let created_at: String = r.get(19)?;
    let updated_at: String = r.get(20)?;
    let deferred_until: Option<String> = r.get(21)?;

    let trigger_kind = match trigger_type.as_str() {
        "manual" | "scheduled" | "project-event" => trigger_type,
        _ => "manual".to_string(),
    };
    let result_val = result_raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or(Value::Null);
    let perm_val = serde_json::from_str::<Value>(&perm_raw).unwrap_or_else(|_| {
        json!({
            "provider": "codex",
            "modelSelection": { "provider": "codex", "model": "gpt-5.4" },
            "runtimeMode": "approval-required",
            "interactionMode": "default",
            "worktreeMode": "auto",
            "allowedCapabilities": ["send-turn"],
            "createdAt": created_at,
        })
    });

    Ok(json!({
        "id": id,
        "automationId": automation_id,
        "projectId": project_id,
        "threadId": thread_id,
        "turnId": turn_id,
        "trigger": { "type": trigger_kind },
        "status": status,
        "scheduledFor": scheduled_for,
        "deferredUntil": deferred_until,
        "claimedBy": claimed_by,
        "claimedAt": claimed_at,
        "leaseExpiresAt": lease_expires_at,
        "startedAt": started_at,
        "finishedAt": finished_at,
        "threadCreateCommandId": thread_create_command_id,
        "turnStartCommandId": turn_start_command_id,
        "messageId": message_id,
        "error": error,
        "result": result_val,
        "permissionSnapshot": perm_val,
        "createdAt": created_at,
        "updatedAt": updated_at,
    }))
}

const AUTOMATION_RUN_SELECT: &str = "SELECT
    run_id, automation_id, project_id, thread_id, turn_id, trigger_type, status, scheduled_for,
    claimed_by, claimed_at, lease_expires_at, started_at, finished_at, thread_create_command_id,
    turn_start_command_id, message_id, error, result_json, permission_snapshot_json,
    created_at, updated_at, deferred_until
 FROM automation_runs";

impl SqliteStore {
    pub fn create_automation_full(
        &self,
        p: &AutomationCreateParams,
    ) -> Result<Value, SqliteStoreError> {
        let now = now_iso();
        let stop_on_error = i64::from(p.stop_after_consecutive_failures.is_some());
        self.conn.execute(
            "INSERT INTO automation_definitions (
               automation_id, project_id, source_thread_id, name, prompt, schedule_json, enabled,
               next_run_at, model_selection_json, provider_options_json, runtime_mode,
               interaction_mode, worktree_mode, mode, target_thread_id, max_iterations,
               stop_on_error, completion_policy_json, completion_policy_version,
               completion_policy_updated_at, minimum_interval_seconds, max_runtime_seconds,
               retry_policy_json, misfire_policy, acknowledged_risks_json, iteration_count,
               created_at, updated_at, archived_at, proposal_state, heartbeat_cooldown_seconds,
               notification_policy, stop_after_consecutive_failures, consecutive_failure_count,
               disabled_reason, disabled_at, managed_by_project
             ) VALUES (
               ?1, ?2, ?3, ?4, ?5, ?6, ?7,
               ?8, ?9, ?10, ?11,
               ?12, ?13, ?14, ?15, ?16,
               ?17, ?18, 0,
               ?19, ?20, ?21,
               ?22, ?23, ?24, 0,
               ?19, ?19, NULL, ?25, ?26,
               ?27, ?28, 0,
               NULL, NULL, ?29
             )",
            params![
                p.automation_id,
                p.project_id,
                p.source_thread_id,
                p.name,
                p.prompt,
                p.schedule_json,
                i64::from(p.enabled),
                p.next_run_at,
                p.model_selection_json,
                p.provider_options_json,
                p.runtime_mode,
                p.interaction_mode,
                p.worktree_mode,
                p.mode,
                p.target_thread_id,
                p.max_iterations,
                stop_on_error,
                p.completion_policy_json,
                now,
                p.minimum_interval_seconds.max(1),
                p.max_runtime_seconds,
                p.retry_policy_json,
                p.misfire_policy,
                p.acknowledged_risks_json,
                p.proposal_state,
                p.heartbeat_cooldown_seconds.max(0),
                p.notification_policy,
                p.stop_after_consecutive_failures,
                i64::from(p.managed_by_project),
            ],
        )?;
        self.get_automation_json(&p.automation_id)?
            .ok_or_else(|| SqliteStoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))
    }

    pub fn get_automation_json(&self, automation_id: &str) -> Result<Option<Value>, SqliteStoreError> {
        let sql = format!("{AUTOMATION_DEF_SELECT} WHERE automation_id = ?1");
        self.conn
            .query_row(&sql, params![automation_id], decode_automation_definition_row)
            .optional()
            .map_err(Into::into)
    }

    pub fn list_automations_full(
        &self,
        project_id: Option<&str>,
        include_archived: bool,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut clauses = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        if !include_archived {
            clauses.push("archived_at IS NULL".to_string());
        }
        if let Some(pid) = project_id {
            values.push(rusqlite::types::Value::Text(pid.to_string()));
            clauses.push(format!("project_id = ?{}", values.len()));
        }
        let where_clause = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };
        let sql = format!("{AUTOMATION_DEF_SELECT}{where_clause} ORDER BY created_at DESC, automation_id DESC");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(values), decode_automation_definition_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn update_automation_full(
        &self,
        automation_id: &str,
        p: &AutomationUpdateParams,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let Some(current) = self.get_automation_json(automation_id)? else {
            return Ok(None);
        };
        let now = now_iso();

        let project_id = p
            .project_id
            .clone()
            .unwrap_or_else(|| current["projectId"].as_str().unwrap_or_default().to_string());
        let source_thread_id = match &p.source_thread_id {
            Some(v) => v.clone(),
            None => current["sourceThreadId"].as_str().map(ToString::to_string),
        };
        let name = p
            .name
            .clone()
            .unwrap_or_else(|| current["name"].as_str().unwrap_or_default().to_string());
        let prompt = p
            .prompt
            .clone()
            .unwrap_or_else(|| current["prompt"].as_str().unwrap_or_default().to_string());
        let schedule_json = p
            .schedule_json
            .clone()
            .unwrap_or_else(|| serde_json::to_string(&current["schedule"]).unwrap_or_else(|_| r#"{"type":"manual"}"#.to_string()));
        let enabled = p
            .enabled
            .unwrap_or_else(|| current["enabled"].as_bool().unwrap_or(true));
        let next_run_at = match &p.next_run_at {
            Some(v) => v.clone(),
            None => current["nextRunAt"].as_str().map(ToString::to_string),
        };
        let model_selection_json = p
            .model_selection_json
            .clone()
            .unwrap_or_else(|| serde_json::to_string(&current["modelSelection"]).unwrap_or_else(|_| "{}".to_string()));
        let provider_options_json = match &p.provider_options_json {
            Some(v) => v.clone(),
            None => current
                .get("providerOptions")
                .filter(|v| v.is_object())
                .and_then(|v| serde_json::to_string(v).ok()),
        };
        let runtime_mode = p
            .runtime_mode
            .clone()
            .unwrap_or_else(|| current["runtimeMode"].as_str().unwrap_or("approval-required").to_string());
        let interaction_mode = p
            .interaction_mode
            .clone()
            .unwrap_or_else(|| current["interactionMode"].as_str().unwrap_or("default").to_string());
        let worktree_mode = p
            .worktree_mode
            .clone()
            .unwrap_or_else(|| current["worktreeMode"].as_str().unwrap_or("auto").to_string());
        let mode = p
            .mode
            .clone()
            .unwrap_or_else(|| current["mode"].as_str().unwrap_or("standalone").to_string());
        let target_thread_id = match &p.target_thread_id {
            Some(v) => v.clone(),
            None => current["targetThreadId"].as_str().map(ToString::to_string),
        };
        let proposal_state = match &p.proposal_state {
            Some(v) => v.clone(),
            None => current["proposalState"].as_str().map(ToString::to_string),
        };
        let notification_policy = p
            .notification_policy
            .clone()
            .unwrap_or_else(|| current["notificationPolicy"].as_str().unwrap_or("all").to_string());
        let heartbeat_cooldown_seconds = p
            .heartbeat_cooldown_seconds
            .unwrap_or_else(|| current["heartbeatCooldownSeconds"].as_i64().unwrap_or(60));
        let max_iterations = match p.max_iterations {
            Some(v) => v,
            None => current["maxIterations"].as_i64(),
        };
        let stop_after_consecutive_failures = match p.stop_after_consecutive_failures {
            Some(v) => v,
            None => current["stopAfterConsecutiveFailures"].as_i64(),
        };
        let current_cp_json = serde_json::to_string(&current["completionPolicy"])
            .unwrap_or_else(|_| r#"{"type":"none"}"#.to_string());
        let (completion_policy_json, cp_version, cp_updated_at) = match &p.completion_policy_json {
            Some(cp) if cp != &current_cp_json => (
                cp.clone(),
                current["completionPolicyVersion"].as_i64().unwrap_or(0) + 1,
                now.clone(),
            ),
            _ => (
                current_cp_json,
                current["completionPolicyVersion"].as_i64().unwrap_or(0),
                current["completionPolicyUpdatedAt"]
                    .as_str()
                    .unwrap_or("1970-01-01T00:00:00.000Z")
                    .to_string(),
            ),
        };
        let minimum_interval_seconds = p
            .minimum_interval_seconds
            .unwrap_or_else(|| current["minimumIntervalSeconds"].as_i64().unwrap_or(60));
        let max_runtime_seconds = match p.max_runtime_seconds {
            Some(v) => v,
            None => current["maxRuntimeSeconds"].as_i64(),
        };
        let retry_policy_json = p
            .retry_policy_json
            .clone()
            .unwrap_or_else(|| serde_json::to_string(&current["retryPolicy"]).unwrap_or_else(|_| r#"{"type":"none"}"#.to_string()));
        let misfire_policy = p
            .misfire_policy
            .clone()
            .unwrap_or_else(|| current["misfirePolicy"].as_str().unwrap_or("coalesce").to_string());
        let acknowledged_risks_json = p
            .acknowledged_risks_json
            .clone()
            .unwrap_or_else(|| serde_json::to_string(&current["acknowledgedRisks"]).unwrap_or_else(|_| "[]".to_string()));
        let (disabled_reason, disabled_at, consecutive_failure_count) = if p.enabled == Some(true) {
            (None, None, 0i64)
        } else if p.enabled == Some(false) && current["enabled"].as_bool().unwrap_or(true) {
            (
                Some("user".to_string()),
                Some(now.clone()),
                current["consecutiveFailureCount"].as_i64().unwrap_or(0),
            )
        } else {
            (
                current["disabledReason"].as_str().map(ToString::to_string),
                current["disabledAt"].as_str().map(ToString::to_string),
                current["consecutiveFailureCount"].as_i64().unwrap_or(0),
            )
        };

        self.conn.execute(
            "UPDATE automation_definitions SET
               project_id = ?1,
               source_thread_id = ?2,
               name = ?3,
               prompt = ?4,
               schedule_json = ?5,
               enabled = ?6,
               next_run_at = ?7,
               model_selection_json = ?8,
               provider_options_json = ?9,
               runtime_mode = ?10,
               interaction_mode = ?11,
               worktree_mode = ?12,
               mode = ?13,
               target_thread_id = ?14,
               proposal_state = ?15,
               notification_policy = ?16,
               heartbeat_cooldown_seconds = ?17,
               max_iterations = ?18,
               stop_after_consecutive_failures = ?19,
               stop_on_error = ?20,
               completion_policy_json = ?21,
               completion_policy_version = ?22,
               completion_policy_updated_at = ?23,
               minimum_interval_seconds = ?24,
               max_runtime_seconds = ?25,
               retry_policy_json = ?26,
               misfire_policy = ?27,
               acknowledged_risks_json = ?28,
               consecutive_failure_count = ?29,
               disabled_reason = ?30,
               disabled_at = ?31,
               updated_at = ?32
             WHERE automation_id = ?33",
            params![
                project_id,
                source_thread_id,
                name,
                prompt,
                schedule_json,
                i64::from(enabled),
                next_run_at,
                model_selection_json,
                provider_options_json,
                runtime_mode,
                interaction_mode,
                worktree_mode,
                mode,
                target_thread_id,
                proposal_state,
                notification_policy,
                heartbeat_cooldown_seconds.max(0),
                max_iterations,
                stop_after_consecutive_failures,
                i64::from(stop_after_consecutive_failures.is_some()),
                completion_policy_json,
                cp_version,
                cp_updated_at,
                minimum_interval_seconds.max(1),
                max_runtime_seconds,
                retry_policy_json,
                misfire_policy,
                acknowledged_risks_json,
                consecutive_failure_count,
                disabled_reason,
                disabled_at,
                now,
                automation_id,
            ],
        )?;
        self.get_automation_json(automation_id)
    }

    pub fn resolve_automation_proposal(
        &self,
        automation_id: &str,
        resolution: &str,
        next_run_at: Option<&str>,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let now = now_iso();
        let accepted = resolution == "accepted";
        let archived_at: Option<&str> = if accepted { None } else { Some(now.as_str()) };
        let changed = self.conn.execute(
            "UPDATE automation_definitions
             SET proposal_state = ?1,
                 enabled = ?2,
                 next_run_at = ?3,
                 archived_at = ?4,
                 updated_at = ?5
             WHERE automation_id = ?6 AND proposal_state = 'pending' AND archived_at IS NULL",
            params![
                resolution,
                i64::from(accepted),
                if accepted { next_run_at } else { None },
                archived_at,
                now,
                automation_id,
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        self.get_automation_json(automation_id)
    }

    pub fn get_automation_memory_json(
        &self,
        automation_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT automation_id, content, updated_at FROM automation_memory WHERE automation_id = ?1",
                params![automation_id],
                |r| {
                    Ok(json!({
                        "automationId": r.get::<_, String>(0)?,
                        "content": r.get::<_, String>(1)?,
                        "updatedAt": r.get::<_, String>(2)?,
                    }))
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_automation_memories_json(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let (sql, param_vec): (&str, Vec<&str>) = match project_id {
            Some(pid) => (
                "SELECT m.automation_id, m.content, m.updated_at
                 FROM automation_memory m
                 INNER JOIN automation_definitions d ON d.automation_id = m.automation_id
                 WHERE d.project_id = ?1
                 ORDER BY m.updated_at DESC",
                vec![pid],
            ),
            None => (
                "SELECT automation_id, content, updated_at
                 FROM automation_memory
                 ORDER BY updated_at DESC",
                vec![],
            ),
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(param_vec), |r| {
                Ok(json!({
                    "automationId": r.get::<_, String>(0)?,
                    "content": r.get::<_, String>(1)?,
                    "updatedAt": r.get::<_, String>(2)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_automation_memory(
        &self,
        automation_id: &str,
        content: &str,
    ) -> Result<Value, SqliteStoreError> {
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO automation_memory (automation_id, content, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(automation_id) DO UPDATE SET content = excluded.content, updated_at = excluded.updated_at",
            params![automation_id, content, now],
        )?;
        Ok(json!({
            "automationId": automation_id,
            "content": content,
            "updatedAt": now,
        }))
    }

    pub fn create_automation_run(
        &self,
        run_id: &str,
        automation_id: &str,
        project_id: &str,
        thread_id: Option<&str>,
        trigger_type: &str,
        status: &str,
        thread_create_command_id: Option<&str>,
        turn_start_command_id: Option<&str>,
        message_id: Option<&str>,
        permission_snapshot_json: &str,
    ) -> Result<Value, SqliteStoreError> {
        let now = now_iso();
        let started_at: Option<&str> = if status == "running" {
            Some(now.as_str())
        } else {
            None
        };
        self.conn.execute(
            "INSERT INTO automation_runs (
               run_id, automation_id, project_id, thread_id, turn_id, trigger_type, status,
               scheduled_for, claimed_by, claimed_at, lease_expires_at, started_at, finished_at,
               thread_create_command_id, turn_start_command_id, message_id, error, result_json,
               permission_snapshot_json, created_at, updated_at, deferred_until
             ) VALUES (
               ?1, ?2, ?3, ?4, NULL, ?5, ?6,
               ?7, 'saint-server', ?7, NULL, ?8, NULL,
               ?9, ?10, ?11, NULL, NULL,
               ?12, ?7, ?7, NULL
             )",
            params![
                run_id,
                automation_id,
                project_id,
                thread_id,
                trigger_type,
                status,
                now,
                started_at,
                thread_create_command_id,
                turn_start_command_id,
                message_id,
                permission_snapshot_json,
            ],
        )?;
        self.conn.execute(
            "UPDATE automation_definitions
             SET iteration_count = iteration_count + 1, updated_at = ?1
             WHERE automation_id = ?2",
            params![now, automation_id],
        )?;
        self.get_automation_run_json(run_id)?
            .ok_or_else(|| SqliteStoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))
    }

    pub fn get_automation_run_json(&self, run_id: &str) -> Result<Option<Value>, SqliteStoreError> {
        let sql = format!("{AUTOMATION_RUN_SELECT} WHERE run_id = ?1");
        self.conn
            .query_row(&sql, params![run_id], decode_automation_run_row)
            .optional()
            .map_err(Into::into)
    }

    pub fn list_automation_runs_json(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let (sql, param_vec): (String, Vec<&str>) = match project_id {
            Some(pid) => (
                format!("{AUTOMATION_RUN_SELECT} WHERE project_id = ?1 ORDER BY scheduled_for DESC, run_id DESC LIMIT 200"),
                vec![pid],
            ),
            None => (
                format!("{AUTOMATION_RUN_SELECT} ORDER BY scheduled_for DESC, run_id DESC LIMIT 200"),
                vec![],
            ),
        };
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(param_vec), decode_automation_run_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn cancel_automation_run(&self, run_id: &str) -> Result<Option<Value>, SqliteStoreError> {
        let Some(current) = self.get_automation_run_json(run_id)? else {
            return Ok(None);
        };
        let status = current["status"].as_str().unwrap_or_default();
        if matches!(
            status,
            "succeeded" | "failed" | "cancelled" | "interrupted" | "skipped"
        ) {
            return Ok(Some(current));
        }
        let now = now_iso();
        let mut result = current["result"].clone();
        if !result.is_object() {
            result = json!({
                "outcome": "unknown",
                "summary": "Cancelled by user.",
                "unread": false,
                "archivedAt": Value::Null,
            });
        }
        let result_json = serde_json::to_string(&result).unwrap_or_else(|_| "null".to_string());
        self.conn.execute(
            "UPDATE automation_runs
             SET status = 'cancelled',
                 finished_at = COALESCE(finished_at, ?1),
                 result_json = ?2,
                 updated_at = ?1
             WHERE run_id = ?3",
            params![now, result_json, run_id],
        )?;
        self.get_automation_run_json(run_id)
    }

    pub fn mark_automation_run_read(
        &self,
        run_id: &str,
        unread: bool,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let Some(current) = self.get_automation_run_json(run_id)? else {
            return Ok(None);
        };
        let now = now_iso();
        let mut result = if current["result"].is_object() {
            current["result"].clone()
        } else {
            json!({
                "outcome": "unknown",
                "summary": Value::Null,
                "unread": unread,
                "archivedAt": Value::Null,
            })
        };
        result["unread"] = Value::Bool(unread);
        let result_json = serde_json::to_string(&result).unwrap_or_else(|_| "{}".to_string());
        self.conn.execute(
            "UPDATE automation_runs SET result_json = ?1, updated_at = ?2 WHERE run_id = ?3",
            params![result_json, now, run_id],
        )?;
        self.get_automation_run_json(run_id)
    }

    pub fn archive_automation_run(
        &self,
        run_id: &str,
        archived: bool,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let Some(current) = self.get_automation_run_json(run_id)? else {
            return Ok(None);
        };
        let now = now_iso();
        let mut result = if current["result"].is_object() {
            current["result"].clone()
        } else {
            json!({
                "outcome": "unknown",
                "summary": Value::Null,
                "unread": false,
                "archivedAt": Value::Null,
            })
        };
        if archived {
            result["unread"] = Value::Bool(false);
            result["archivedAt"] = Value::String(now.clone());
        } else {
            result["archivedAt"] = Value::Null;
        }
        let result_json = serde_json::to_string(&result).unwrap_or_else(|_| "{}".to_string());
        self.conn.execute(
            "UPDATE automation_runs SET result_json = ?1, updated_at = ?2 WHERE run_id = ?3",
            params![result_json, now, run_id],
        )?;
        self.get_automation_run_json(run_id)
    }
}

// ---------------------------------------------------------------------------
// Ledger export & content-addressed handles
// ---------------------------------------------------------------------------

impl SqliteStore {
    pub fn export_ledger_jsonl(&self) -> Result<String, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, ts, kind, actor, flow_id, node_id, payload_json, prev_hash, hash, sig
             FROM ledger_events ORDER BY seq ASC",
        )?;
        let header = serde_json::to_string(&json!({
            "kind": "ledger.header",
            "algorithm": "sha256",
        }))
        .unwrap_or_else(|_| r#"{"kind":"ledger.header","algorithm":"sha256"}"#.to_string());
        let mut lines = vec![header];
        let rows = stmt.query_map([], |r| {
            Ok(json!({
                "seq": r.get::<_, i64>(0)?,
                "ts": r.get::<_, String>(1)?,
                "kind": r.get::<_, String>(2)?,
                "actor": r.get::<_, String>(3)?,
                "flowId": r.get::<_, Option<String>>(4)?,
                "nodeId": r.get::<_, Option<String>>(5)?,
                "payload": serde_json::from_str::<Value>(&r.get::<_, String>(6)?).unwrap_or(Value::Null),
                "prevHash": r.get::<_, String>(7)?,
                "hash": r.get::<_, String>(8)?,
                "sig": r.get::<_, String>(9)?,
            }))
        })?;
        for row in rows {
            let val = row?;
            if let Ok(line) = serde_json::to_string(&val) {
                lines.push(line);
            }
        }
        Ok(lines.join("\n"))
    }

    pub fn put_ledger_handle(
        &self,
        kind: &str,
        content: &str,
        mime: &str,
        provenance: &str,
        taint: &str,
        created_by: &str,
    ) -> Result<String, SqliteStoreError> {
        let digest = sha256_hex(content);
        let handle = format!("{kind}:{}", &digest[..12]);
        let now = now_iso();
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        let _ = encoder.write_all(content.as_bytes());
        let compressed = encoder.finish().unwrap_or_else(|_| content.as_bytes().to_vec());
        let size = i64::try_from(content.len()).unwrap_or(i64::MAX);
        self.conn.execute(
            "INSERT INTO ledger_handles (handle, sha256, size, mime, provenance, taint, created_by, created_at, blob)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(sha256) DO NOTHING",
            params![
                handle,
                digest,
                size,
                mime,
                provenance,
                taint,
                created_by,
                now,
                compressed
            ],
        )?;
        Ok(handle)
    }

    pub fn get_ledger_handle(
        &self,
        handle: &str,
        from_line: Option<usize>,
        to_line: Option<usize>,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT handle, size, mime, provenance, taint, created_at, blob
                 FROM ledger_handles WHERE handle = ?1",
                params![handle],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Vec<u8>>(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((handle, size, mime, provenance, taint, created_at, blob)) = row else {
            return Ok(None);
        };
        let mut decoded = String::new();
        let text = if GzDecoder::new(blob.as_slice()).read_to_string(&mut decoded).is_ok() {
            decoded
        } else {
            String::from_utf8_lossy(&blob).into_owned()
        };
        let all_lines: Vec<&str> = text.split('\n').collect();
        let total_lines = all_lines.len();
        let content = if from_line.is_some() || to_line.is_some() {
            let start = from_line.unwrap_or(1).saturating_sub(1).min(total_lines);
            let end = to_line.unwrap_or(total_lines).min(total_lines);
            if start < end {
                all_lines[start..end].join("\n")
            } else {
                String::new()
            }
        } else {
            text
        };
        Ok(Some(json!({
            "handle": handle,
            "mime": mime,
            "provenance": provenance,
            "taint": taint,
            "createdAt": created_at,
            "size": size.max(0),
            "content": content,
            "totalLines": total_lines,
        })))
    }
}

// ---------------------------------------------------------------------------
// Flows (FlowRunView, nodes, edge approvals)
// ---------------------------------------------------------------------------

impl SqliteStore {
    pub fn get_flow_run_view(&self, flow_id: &str) -> Result<Option<Value>, SqliteStoreError> {
        let run_raw: Option<String> = self
            .conn
            .query_row(
                "SELECT record_json FROM flow_runs WHERE flow_id = ?1",
                params![flow_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(run_raw) = run_raw else {
            return Ok(None);
        };
        let run: Value = serde_json::from_str(&run_raw).unwrap_or_else(|_| json!({}));
        let mut node_stmt = self.conn.prepare(
            "SELECT record_json FROM flow_nodes WHERE flow_id = ?1 ORDER BY node_id ASC",
        )?;
        let nodes = node_stmt
            .query_map(params![flow_id], |r| {
                let raw: String = r.get(0)?;
                Ok(serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| json!({})))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut edge_stmt = self.conn.prepare(
            "SELECT edge_key FROM flow_edge_approvals WHERE flow_id = ?1 ORDER BY edge_key ASC",
        )?;
        let approved_edges = edge_stmt
            .query_map(params![flow_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(json!({
            "run": run,
            "nodes": nodes,
            "approvedEdges": approved_edges,
        })))
    }

    pub fn upsert_flow_node(
        &self,
        flow_id: &str,
        node_id: &str,
        status: &str,
        thread_id: Option<&str>,
        revision: i64,
        record_json: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO flow_nodes (flow_id, node_id, status, thread_id, revision, record_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(flow_id, node_id) DO UPDATE SET
               status = excluded.status,
               thread_id = excluded.thread_id,
               revision = excluded.revision,
               record_json = excluded.record_json",
            params![flow_id, node_id, status, thread_id, revision, record_json],
        )?;
        Ok(())
    }

    pub fn upsert_flow_edge_approval(
        &self,
        flow_id: &str,
        edge_key: &str,
        approved_by: &str,
    ) -> Result<(), SqliteStoreError> {
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO flow_edge_approvals (flow_id, edge_key, approved_by, approved_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(flow_id, edge_key) DO UPDATE SET
               approved_by = excluded.approved_by,
               approved_at = excluded.approved_at",
            params![flow_id, edge_key, approved_by, now],
        )?;
        Ok(())
    }

    pub fn update_flow_node_status(
        &self,
        flow_id: &str,
        node_id: &str,
        status: &str,
        status_reason: Option<&str>,
    ) -> Result<bool, SqliteStoreError> {
        let existing: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT revision, record_json FROM flow_nodes WHERE flow_id = ?1 AND node_id = ?2",
                params![flow_id, node_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((rev, raw)) = existing else {
            return Ok(false);
        };
        let now = now_iso();
        let next_rev = rev + 1;
        let mut record = serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| json!({}));
        if let Some(obj) = record.as_object_mut() {
            obj.insert("status".into(), Value::String(status.to_string()));
            obj.insert(
                "statusReason".into(),
                status_reason.map(|s| Value::String(s.to_string())).unwrap_or(Value::Null),
            );
            obj.insert("revision".into(), json!(next_rev));
            obj.insert("updatedAt".into(), Value::String(now));
        }
        let updated_json = serde_json::to_string(&record).unwrap_or(raw);
        let changed = self.conn.execute(
            "UPDATE flow_nodes SET status = ?1, revision = ?2, record_json = ?3
             WHERE flow_id = ?4 AND node_id = ?5",
            params![status, next_rev, updated_json, flow_id, node_id],
        )?;
        Ok(changed > 0)
    }
}

// ---------------------------------------------------------------------------
// External MCP integrations (DB-backed)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalMcpProjectGrantRow {
    pub project_id: String,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct ExternalMcpIntegrationRecord {
    pub integration_id: String,
    pub name: String,
    pub audience: String,
    pub client_kind: String,
    pub capabilities: Vec<String>,
    pub project_scope: String,
    pub allowed_projects: Vec<ExternalMcpProjectGrantRow>,
    pub created_at: String,
    pub expires_at: String,
    pub last_used_at: Option<String>,
    pub paired_at: Option<String>,
    pub revoked_at: Option<String>,
    pub rate_limit_per_minute: i64,
    pub concurrency_limit: i64,
}

impl SqliteStore {
    fn load_external_mcp_projects(
        &self,
        integration_id: &str,
    ) -> Result<Vec<ExternalMcpProjectGrantRow>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT p.project_id, COALESCE(pp.title, p.project_id)
             FROM external_mcp_integration_projects p
             LEFT JOIN projection_projects pp ON pp.project_id = p.project_id AND pp.deleted_at IS NULL
             WHERE p.integration_id = ?1
             ORDER BY p.project_id ASC",
        )?;
        let rows = stmt
            .query_map(params![integration_id], |r| {
                Ok(ExternalMcpProjectGrantRow {
                    project_id: r.get(0)?,
                    title: r.get(1)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn create_external_mcp_integration(
        &self,
        integration_id: &str,
        name: &str,
        client_kind: &str,
        capabilities: &[String],
        project_scope: &str,
        project_ids: &[String],
        expires_at: &str,
        pairing_hash: &str,
        pairing_expires_at: &str,
        rate_limit_per_minute: i64,
        concurrency_limit: i64,
    ) -> Result<ExternalMcpIntegrationRecord, SqliteStoreError> {
        let now = now_iso();
        let caps_json = serde_json::to_string(capabilities).unwrap_or_else(|_| "[]".to_string());
        self.conn.execute(
            "INSERT INTO external_mcp_integrations (
               integration_id, name, audience, client_kind, credential_hash, capabilities_json,
               created_at, expires_at, last_used_at, paired_at, revoked_at,
               rate_limit_per_minute, concurrency_limit, project_scope
             ) VALUES (
               ?1, ?2, 'saint.external-mcp', ?3, NULL, ?4,
               ?5, ?6, NULL, NULL, NULL,
               ?7, ?8, ?9
             )",
            params![
                integration_id,
                name,
                client_kind,
                caps_json,
                now,
                expires_at,
                rate_limit_per_minute,
                concurrency_limit,
                project_scope,
            ],
        )?;
        if project_scope == "selected" {
            for pid in project_ids {
                self.conn.execute(
                    "INSERT OR IGNORE INTO external_mcp_integration_projects (integration_id, project_id)
                     VALUES (?1, ?2)",
                    params![integration_id, pid],
                )?;
            }
        }
        self.conn.execute(
            "INSERT INTO external_mcp_pairing_codes (pairing_hash, integration_id, created_at, expires_at, consumed_at)
             VALUES (?1, ?2, ?3, ?4, NULL)",
            params![pairing_hash, integration_id, now, pairing_expires_at],
        )?;
        self.get_external_mcp_integration_record(integration_id)?
            .ok_or_else(|| SqliteStoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))
    }

    pub fn get_external_mcp_integration_record(
        &self,
        integration_id: &str,
    ) -> Result<Option<ExternalMcpIntegrationRecord>, SqliteStoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT integration_id, name, audience, client_kind, capabilities_json,
                        created_at, expires_at, last_used_at, paired_at, revoked_at,
                        rate_limit_per_minute, concurrency_limit, project_scope
                 FROM external_mcp_integrations WHERE integration_id = ?1",
                params![integration_id],
                |r| {
                    let caps_raw: String = r.get(4)?;
                    let capabilities =
                        serde_json::from_str::<Vec<String>>(&caps_raw).unwrap_or_default();
                    Ok(ExternalMcpIntegrationRecord {
                        integration_id: r.get(0)?,
                        name: r.get(1)?,
                        audience: r.get(2)?,
                        client_kind: r.get(3)?,
                        capabilities,
                        project_scope: r.get(12)?,
                        allowed_projects: Vec::new(),
                        created_at: r.get(5)?,
                        expires_at: r.get(6)?,
                        last_used_at: r.get(7)?,
                        paired_at: r.get(8)?,
                        revoked_at: r.get(9)?,
                        rate_limit_per_minute: r.get(10)?,
                        concurrency_limit: r.get(11)?,
                    })
                },
            )
            .optional()?;
        let Some(mut record) = row else {
            return Ok(None);
        };
        record.allowed_projects = self.load_external_mcp_projects(&record.integration_id)?;
        Ok(Some(record))
    }

    pub fn list_external_mcp_integration_records(
        &self,
    ) -> Result<Vec<ExternalMcpIntegrationRecord>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT integration_id, name, audience, client_kind, capabilities_json,
                    created_at, expires_at, last_used_at, paired_at, revoked_at,
                    rate_limit_per_minute, concurrency_limit, project_scope
             FROM external_mcp_integrations
             ORDER BY created_at DESC",
        )?;
        let mut records = stmt
            .query_map([], |r| {
                let caps_raw: String = r.get(4)?;
                let capabilities =
                    serde_json::from_str::<Vec<String>>(&caps_raw).unwrap_or_default();
                Ok(ExternalMcpIntegrationRecord {
                    integration_id: r.get(0)?,
                    name: r.get(1)?,
                    audience: r.get(2)?,
                    client_kind: r.get(3)?,
                    capabilities,
                    project_scope: r.get(12)?,
                    allowed_projects: Vec::new(),
                    created_at: r.get(5)?,
                    expires_at: r.get(6)?,
                    last_used_at: r.get(7)?,
                    paired_at: r.get(8)?,
                    revoked_at: r.get(9)?,
                    rate_limit_per_minute: r.get(10)?,
                    concurrency_limit: r.get(11)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for record in &mut records {
            record.allowed_projects = self.load_external_mcp_projects(&record.integration_id)?;
        }
        Ok(records)
    }

    pub fn revoke_external_mcp_integration(
        &self,
        integration_id: &str,
    ) -> Result<bool, SqliteStoreError> {
        let now = now_iso();
        self.conn.execute(
            "DELETE FROM external_mcp_pairing_codes WHERE integration_id = ?1",
            params![integration_id],
        )?;
        let changed = self.conn.execute(
            "UPDATE external_mcp_integrations
             SET revoked_at = ?1, credential_hash = NULL
             WHERE integration_id = ?2 AND revoked_at IS NULL",
            params![now, integration_id],
        )?;
        Ok(changed > 0)
    }

    pub fn refresh_external_mcp_pairing_code(
        &self,
        integration_id: &str,
        pairing_hash: &str,
        pairing_expires_at: &str,
    ) -> Result<Option<ExternalMcpIntegrationRecord>, SqliteStoreError> {
        let Some(record) = self.get_external_mcp_integration_record(integration_id)? else {
            return Ok(None);
        };
        if record.revoked_at.is_some() {
            return Ok(None);
        }
        let now = now_iso();
        self.conn.execute(
            "DELETE FROM external_mcp_pairing_codes WHERE integration_id = ?1",
            params![integration_id],
        )?;
        self.conn.execute(
            "INSERT INTO external_mcp_pairing_codes (pairing_hash, integration_id, created_at, expires_at, consumed_at)
             VALUES (?1, ?2, ?3, ?4, NULL)",
            params![pairing_hash, integration_id, now, pairing_expires_at],
        )?;
        self.get_external_mcp_integration_record(integration_id)
    }
}

// ---------------------------------------------------------------------------
// Pull Request Auto-Fix
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PullRequestAutoFixRecord {
    pub thread_id: String,
    pub pull_request_url: String,
    pub requested_pull_request_url: Option<String>,
    pub status: String,
    pub pause_reason: Option<String>,
    pub attempts: i64,
    pub last_handled_head_sha: Option<String>,
    pub updated_at: String,
}

impl PullRequestAutoFixRecord {
    pub fn to_contract_json(&self) -> Value {
        let mut obj = json!({
            "threadId": self.thread_id,
            "pullRequestUrl": self.pull_request_url,
            "status": self.status,
            "pauseReason": self.pause_reason,
            "attempts": self.attempts.max(0),
            "lastHandledHeadSha": self.last_handled_head_sha,
            "updatedAt": self.updated_at,
        });
        if let Some(requested) = &self.requested_pull_request_url {
            obj["requestedPullRequestUrl"] = Value::String(requested.clone());
        }
        obj
    }
}

impl SqliteStore {
    pub fn upsert_pull_request_auto_fix(
        &self,
        thread_id: &str,
        pull_request_url: &str,
        requested_pull_request_url: Option<&str>,
        status: &str,
        pause_reason: Option<&str>,
        attempts: i64,
        last_handled_head_sha: Option<&str>,
    ) -> Result<PullRequestAutoFixRecord, SqliteStoreError> {
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO pull_request_auto_fix (
               thread_id, pull_request_url, requested_pull_request_url, status, pause_reason,
               attempts, last_handled_head_sha, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(thread_id, pull_request_url) DO UPDATE SET
               requested_pull_request_url = COALESCE(excluded.requested_pull_request_url, pull_request_auto_fix.requested_pull_request_url),
               status = excluded.status,
               pause_reason = excluded.pause_reason,
               attempts = excluded.attempts,
               last_handled_head_sha = excluded.last_handled_head_sha,
               updated_at = excluded.updated_at",
            params![
                thread_id,
                pull_request_url,
                requested_pull_request_url,
                status,
                pause_reason,
                attempts.max(0),
                last_handled_head_sha,
                now,
            ],
        )?;
        Ok(PullRequestAutoFixRecord {
            thread_id: thread_id.to_string(),
            pull_request_url: pull_request_url.to_string(),
            requested_pull_request_url: requested_pull_request_url.map(ToString::to_string),
            status: status.to_string(),
            pause_reason: pause_reason.map(ToString::to_string),
            attempts: attempts.max(0),
            last_handled_head_sha: last_handled_head_sha.map(ToString::to_string),
            updated_at: now,
        })
    }

    pub fn list_all_active_pull_request_auto_fix(
        &self,
    ) -> Result<Vec<PullRequestAutoFixRecord>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id, pull_request_url, requested_pull_request_url, status, pause_reason,
                    attempts, last_handled_head_sha, updated_at
             FROM pull_request_auto_fix
             WHERE status != 'paused'
             ORDER BY updated_at ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(PullRequestAutoFixRecord {
                    thread_id: r.get(0)?,
                    pull_request_url: r.get(1)?,
                    requested_pull_request_url: r.get(2)?,
                    status: r.get(3)?,
                    pause_reason: r.get(4)?,
                    attempts: r.get(5)?,
                    last_handled_head_sha: r.get(6)?,
                    updated_at: r.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_thread_session_status(&self, thread_id: &str) -> Result<Option<String>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT status FROM projection_thread_sessions WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }
}

// ---------------------------------------------------------------------------
// Thread Diagnostics (events + runtime)
// ---------------------------------------------------------------------------

impl SqliteStore {
    pub fn read_thread_orchestration_diagnostics(
        &self,
        thread_id: &str,
        before_sequence: Option<i64>,
        limit: usize,
        event_types: Option<&[String]>,
        payload_mode: &str,
    ) -> Result<Value, SqliteStoreError> {
        let applied_limit = limit.clamp(1, 200);
        let high_water: i64 = self
            .conn
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events WHERE stream_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )?;
        let fetch_limit = i64::try_from(applied_limit + 1).unwrap_or(201);
        let mut stmt = self.conn.prepare(
            "SELECT sequence, event_id, aggregate_kind, stream_id, stream_version, event_type,
                    occurred_at, command_id, causation_event_id, correlation_id, actor_kind,
                    payload_json, metadata_json
             FROM orchestration_events
             WHERE stream_id = ?1 AND (?2 IS NULL OR sequence < ?2)
             ORDER BY sequence DESC
             LIMIT ?3",
        )?;
        let raw_rows = stmt
            .query_map(params![thread_id, before_sequence, fetch_limit], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, String>(11)?,
                    r.get::<_, String>(12)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut filtered: Vec<(i64, Value)> = Vec::new();
        for (
            seq,
            event_id,
            agg_kind,
            stream_id,
            stream_ver,
            event_type,
            occurred_at,
            command_id,
            causation_event_id,
            correlation_id,
            actor_kind,
            payload_json,
            metadata_json,
        ) in raw_rows
        {
            if let Some(types) = event_types {
                if !types.is_empty() && !types.iter().any(|t| t == &event_type) {
                    continue;
                }
            }
            let payload_val = match payload_mode {
                "none" => Value::Null,
                "full" => serde_json::from_str::<Value>(&payload_json).unwrap_or(Value::Null),
                _ => serde_json::from_str::<Value>(&payload_json).unwrap_or(Value::Null),
            };
            let metadata_val = serde_json::from_str::<Value>(&metadata_json).unwrap_or_else(|_| json!({}));
            filtered.push((
                seq,
                json!({
                    "sequence": seq,
                    "eventId": event_id,
                    "aggregateKind": agg_kind,
                    "streamId": stream_id,
                    "streamVersion": stream_ver,
                    "type": event_type,
                    "occurredAt": occurred_at,
                    "commandId": command_id,
                    "causationEventId": causation_event_id,
                    "correlationId": correlation_id,
                    "actorKind": actor_kind,
                    "payload": payload_val,
                    "metadata": metadata_val,
                }),
            ));
        }
        let page_has_older = filtered.len() > applied_limit;
        filtered.truncate(applied_limit);
        let next_cursor = if page_has_older {
            filtered.last().map(|(seq, _)| seq.to_string())
        } else {
            None
        };
        let events: Vec<Value> = filtered.into_iter().map(|(_, v)| v).collect();
        let mut result = json!({
            "threadId": thread_id,
            "events": events,
            "coverage": {
                "source": "orchestration_events",
                "highWaterSequence": high_water.max(0),
                "durableSourceComplete": true,
                "pageHasOlder": page_has_older,
            },
            "requestedLimit": applied_limit,
            "appliedLimit": applied_limit,
        });
        if let Some(cursor) = next_cursor {
            result["nextCursor"] = Value::String(cursor);
        }
        Ok(result)
    }

    pub fn read_thread_runtime_diagnostics(
        &self,
        thread_id: &str,
        before_sequence: Option<i64>,
        limit: usize,
        event_types: Option<&[String]>,
        turn_id: Option<&str>,
    ) -> Result<Value, SqliteStoreError> {
        let applied_limit = limit.clamp(1, 200);
        let (high_water, oldest_retained, retained_for_thread): (i64, Option<i64>, i64) = self
            .conn
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0), MIN(sequence), COUNT(*)
                 FROM provider_runtime_events WHERE thread_id = ?1",
                params![thread_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
        let fetch_limit = i64::try_from(applied_limit + 1).unwrap_or(201);
        let mut stmt = self.conn.prepare(
            "SELECT sequence, event_id, thread_id, turn_id, lifecycle_generation, event_type, event_json, persisted_at
             FROM provider_runtime_events
             WHERE thread_id = ?1
               AND (?2 IS NULL OR sequence < ?2)
               AND (?3 IS NULL OR turn_id = ?3)
             ORDER BY sequence DESC
             LIMIT ?4",
        )?;
        let raw_rows = stmt
            .query_map(params![thread_id, before_sequence, turn_id, fetch_limit], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut filtered: Vec<(i64, Value)> = Vec::new();
        for (seq, event_id, tid, turn, gen, event_type, event_json, persisted_at) in raw_rows {
            if let Some(types) = event_types {
                if !types.is_empty() && !types.iter().any(|t| t == &event_type) {
                    continue;
                }
            }
            let event_val = serde_json::from_str::<Value>(&event_json).unwrap_or(Value::Null);
            filtered.push((
                seq,
                json!({
                    "sequence": seq,
                    "eventId": event_id,
                    "threadId": tid,
                    "turnId": turn,
                    "lifecycleGeneration": gen,
                    "eventType": event_type,
                    "event": event_val,
                    "persistedAt": persisted_at,
                }),
            ));
        }
        let page_has_older = filtered.len() > applied_limit;
        filtered.truncate(applied_limit);
        let next_cursor = if page_has_older {
            filtered.last().map(|(seq, _)| seq.to_string())
        } else {
            None
        };
        let events: Vec<Value> = filtered.into_iter().map(|(_, v)| v).collect();
        let mut result = json!({
            "threadId": thread_id,
            "events": events,
            "coverage": {
                "source": "provider_runtime_events",
                "highWaterSequence": high_water.max(0),
                "oldestRetainedSequence": oldest_retained.map(|s| s.max(0)),
                "retainedForThread": retained_for_thread.max(0),
                "globalAcceptedEventCap": 50_000,
                "sourceComplete": false,
                "pageHasOlder": page_has_older,
            },
            "requestedLimit": applied_limit,
            "appliedLimit": applied_limit,
        });
        if let Some(cursor) = next_cursor {
            result["nextCursor"] = Value::String(cursor);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_migrated() -> SqliteStore {
        let store = SqliteStore::open_in_memory().expect("open mem");
        store.run_migrations().expect("migrate");
        store
    }

    #[test]
    fn automation_lifecycle_runs_memory_and_proposals() {
        let store = open_migrated();
        let created = store
            .create_automation_full(&AutomationCreateParams {
                automation_id: "auto-1".into(),
                project_id: "proj-1".into(),
                source_thread_id: None,
                name: "Nightly review".into(),
                prompt: "Check CI".into(),
                schedule_json: r#"{"type":"manual"}"#.into(),
                enabled: false,
                next_run_at: None,
                model_selection_json: r#"{"provider":"codex","model":"gpt-5.4"}"#.into(),
                provider_options_json: None,
                runtime_mode: "approval-required".into(),
                interaction_mode: "default".into(),
                worktree_mode: "auto".into(),
                mode: "standalone".into(),
                target_thread_id: None,
                proposal_state: Some("pending".into()),
                notification_policy: "all".into(),
                heartbeat_cooldown_seconds: 60,
                max_iterations: None,
                stop_after_consecutive_failures: Some(3),
                completion_policy_json: r#"{"type":"none"}"#.into(),
                minimum_interval_seconds: 60,
                max_runtime_seconds: Some(3600),
                retry_policy_json: r#"{"type":"none"}"#.into(),
                misfire_policy: "coalesce".into(),
                acknowledged_risks_json: "[]".into(),
                managed_by_project: false,
            })
            .expect("create automation");
        assert_eq!(created["proposalState"], "pending");
        assert!(created["createdAt"].as_str().unwrap().ends_with('Z'));

        let resolved = store
            .resolve_automation_proposal("auto-1", "accepted", None)
            .expect("resolve")
            .expect("some");
        assert_eq!(resolved["proposalState"], "accepted");
        assert_eq!(resolved["enabled"], true);

        let perm = json!({
            "provider": "codex",
            "modelSelection": { "provider": "codex", "model": "gpt-5.4" },
            "runtimeMode": "approval-required",
            "interactionMode": "default",
            "worktreeMode": "auto",
            "allowedCapabilities": ["send-turn"],
            "createdAt": now_iso(),
        });
        let run = store
            .create_automation_run(
                "run-1",
                "auto-1",
                "proj-1",
                Some("t-1"),
                "manual",
                "running",
                None,
                None,
                None,
                &perm.to_string(),
            )
            .expect("create run");
        assert_eq!(run["status"], "running");

        let read_run = store
            .mark_automation_run_read("run-1", false)
            .expect("mark read")
            .expect("some");
        assert_eq!(read_run["result"]["unread"], false);

        let archived_run = store
            .archive_automation_run("run-1", true)
            .expect("archive run")
            .expect("some");
        assert!(archived_run["result"]["archivedAt"].is_string());

        let cancelled = store
            .cancel_automation_run("run-1")
            .expect("cancel")
            .expect("some");
        assert_eq!(cancelled["status"], "cancelled");

        let mem = store
            .upsert_automation_memory("auto-1", "remembered fact")
            .expect("upsert memory");
        assert_eq!(mem["content"], "remembered fact");
        assert_eq!(
            store.get_automation_memory_json("auto-1").expect("get").expect("some")["content"],
            "remembered fact"
        );
    }

    #[test]
    fn ledger_handles_gzip_roundtrip_line_slicing_and_export() {
        let store = open_migrated();
        store
            .append_ledger_event("flow.started", "system", Some("flow-1"), None, r#"{"x":1}"#)
            .expect("append");
        let jsonl = store.export_ledger_jsonl().expect("export");
        let lines: Vec<&str> = jsonl.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("ledger.header"));
        assert!(lines[1].contains("flow.started"));

        let handle = store
            .put_ledger_handle(
                "ev",
                "line1\nline2\nline3\nline4",
                "text/plain",
                "gate:test",
                "trusted",
                "system",
            )
            .expect("put handle");
        assert!(handle.starts_with("ev:"));

        let sliced = store
            .get_ledger_handle(&handle, Some(2), Some(3))
            .expect("get handle")
            .expect("found");
        assert_eq!(sliced["content"], "line2\nline3");
        assert_eq!(sliced["totalLines"], 4);
    }

    #[test]
    fn external_mcp_create_list_refresh_and_revoke() {
        let store = open_migrated();
        store
            .upsert_project(
                "proj-1",
                "project",
                "Saint",
                "/tmp/saint",
                None,
                "[]",
                false,
                None,
                &now_iso(),
                &now_iso(),
            )
            .expect("project");
        let rec = store
            .create_external_mcp_integration(
                "mcp-1",
                "Codex CLI",
                "codex",
                &["projects:read".into(), "tasks:create".into()],
                "selected",
                &["proj-1".into()],
                "2099-01-01T00:00:00.000Z",
                &sha256_hex("code-1"),
                "2099-01-01T00:00:00.000Z",
                60,
                4,
            )
            .expect("create");
        assert_eq!(rec.allowed_projects.len(), 1);
        assert_eq!(rec.allowed_projects[0].title, "Saint");

        let refreshed = store
            .refresh_external_mcp_pairing_code("mcp-1", &sha256_hex("code-2"), "2099-01-02T00:00:00.000Z")
            .expect("refresh")
            .expect("some");
        assert_eq!(refreshed.integration_id, "mcp-1");

        assert!(store.revoke_external_mcp_integration("mcp-1").expect("revoke"));
        assert!(!store.revoke_external_mcp_integration("mcp-1").expect("revoke twice"));
        assert!(
            store
                .refresh_external_mcp_pairing_code("mcp-1", &sha256_hex("code-3"), "2099-01-02T00:00:00.000Z")
                .expect("refresh after revoke")
                .is_none()
        );
    }
}
