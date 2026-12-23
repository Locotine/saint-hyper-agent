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

const WAITING_SUMMARY: &str = "Automation run is waiting for input or approval.";

/// Whether a stored result only says that its run waits for the user.
fn is_waiting_result(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw).is_ok_and(|result| result["summary"] == WAITING_SUMMARY)
}

/// The result of a successful run (TypeScript `successfulRunResult`). A decision, title or
/// summary the run reported with `saint_report_automation_result` wins; otherwise a run that
/// continues a thread stays silent unless it said something, and a run with its own thread
/// always notifies. Only a notifying run under the `all` policy is unread.
fn succeeded_run_result(
    mode: &str,
    notification_policy: &str,
    reported: Option<Value>,
    assistant_text: Option<&str>,
) -> Value {
    let continues_thread = matches!(mode, "heartbeat" | "dedicated");
    let mut result = reported.unwrap_or_else(|| json!({}));
    let decision = result["decision"]
        .as_str()
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            let said_something = assistant_text.is_some_and(|t| !t.trim().is_empty());
            if !continues_thread || said_something {
                "notify".into()
            } else {
                "silent".into()
            }
        });
    if !result["outcome"].is_string() {
        result["outcome"] = json!("unknown");
    }
    if result["summary"].is_null() {
        // TypeScript `automationRunResultSummary`: trimmed, at most 2,000 characters.
        result["summary"] = json!(assistant_text
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| t.chars().take(2_000).collect::<String>()));
    }
    result["unread"] = json!(decision == "notify" && notification_policy != "failed-runs-only");
    result["decision"] = json!(decision);
    if result["archivedAt"].is_null() {
        result["archivedAt"] = Value::Null;
    }
    result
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
               ?17, ?18, 1,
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

    pub fn get_automation_json(
        &self,
        automation_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let sql = format!("{AUTOMATION_DEF_SELECT} WHERE automation_id = ?1");
        self.conn
            .query_row(
                &sql,
                params![automation_id],
                decode_automation_definition_row,
            )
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
        let sql = format!(
            "{AUTOMATION_DEF_SELECT}{where_clause} ORDER BY created_at DESC, automation_id DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(values),
                decode_automation_definition_row,
            )?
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

        let project_id = p.project_id.clone().unwrap_or_else(|| {
            current["projectId"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        });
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
        let schedule_json = p.schedule_json.clone().unwrap_or_else(|| {
            serde_json::to_string(&current["schedule"])
                .unwrap_or_else(|_| r#"{"type":"manual"}"#.to_string())
        });
        let enabled = p
            .enabled
            .unwrap_or_else(|| current["enabled"].as_bool().unwrap_or(true));
        let next_run_at = match &p.next_run_at {
            Some(v) => v.clone(),
            None => current["nextRunAt"].as_str().map(ToString::to_string),
        };
        let model_selection_json = p.model_selection_json.clone().unwrap_or_else(|| {
            serde_json::to_string(&current["modelSelection"]).unwrap_or_else(|_| "{}".to_string())
        });
        let provider_options_json = match &p.provider_options_json {
            Some(v) => v.clone(),
            None => current
                .get("providerOptions")
                .filter(|v| v.is_object())
                .and_then(|v| serde_json::to_string(v).ok()),
        };
        let runtime_mode = p.runtime_mode.clone().unwrap_or_else(|| {
            current["runtimeMode"]
                .as_str()
                .unwrap_or("approval-required")
                .to_string()
        });
        let interaction_mode = p.interaction_mode.clone().unwrap_or_else(|| {
            current["interactionMode"]
                .as_str()
                .unwrap_or("default")
                .to_string()
        });
        let worktree_mode = p.worktree_mode.clone().unwrap_or_else(|| {
            current["worktreeMode"]
                .as_str()
                .unwrap_or("auto")
                .to_string()
        });
        let mode = p
            .mode
            .clone()
            .unwrap_or_else(|| current["mode"].as_str().unwrap_or("standalone").to_string());
        // Another mode releases the thread: it needs none, one the caller names, or its own.
        // A dedicated automation made its thread, so only a change of mode takes it away.
        let kept = current["targetThreadId"].as_str().map(ToString::to_string);
        let same_mode = current["mode"] == mode.as_str();
        let target_thread_id = match (&p.target_thread_id, mode.as_str()) {
            (_, "dedicated") if same_mode => kept,
            (_, "dedicated") => None,
            (Some(v), _) => v.clone(),
            (None, _) if same_mode => kept,
            (None, _) => None,
        };
        let proposal_state = match &p.proposal_state {
            Some(v) => v.clone(),
            None => current["proposalState"].as_str().map(ToString::to_string),
        };
        let notification_policy = p.notification_policy.clone().unwrap_or_else(|| {
            current["notificationPolicy"]
                .as_str()
                .unwrap_or("all")
                .to_string()
        });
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
                current["completionPolicyVersion"].as_i64().unwrap_or(1) + 1,
                now.clone(),
            ),
            _ => (
                current_cp_json,
                current["completionPolicyVersion"].as_i64().unwrap_or(1),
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
        let retry_policy_json = p.retry_policy_json.clone().unwrap_or_else(|| {
            serde_json::to_string(&current["retryPolicy"])
                .unwrap_or_else(|_| r#"{"type":"none"}"#.to_string())
        });
        let misfire_policy = p.misfire_policy.clone().unwrap_or_else(|| {
            current["misfirePolicy"]
                .as_str()
                .unwrap_or("coalesce")
                .to_string()
        });
        let acknowledged_risks_json = p.acknowledged_risks_json.clone().unwrap_or_else(|| {
            serde_json::to_string(&current["acknowledgedRisks"])
                .unwrap_or_else(|_| "[]".to_string())
        });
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

    /// Keeps the thread a dedicated automation made: later runs go on in it.
    pub fn set_automation_thread(&self, id: &str, thread: &str) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE automation_definitions SET target_thread_id=?2, updated_at=?3
             WHERE automation_id=?1 AND mode='dedicated'",
            params![id, thread, now_iso()],
        )?;
        Ok(())
    }

    /// Why a scheduled run cannot go on in `thread` now, apart from what the thread itself
    /// is doing: another automation is at work in it, or may be about to stop.
    pub fn automation_thread_claim(
        &self,
        thread: &str,
    ) -> Result<Option<&'static str>, SqliteStoreError> {
        let active: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM automation_runs WHERE thread_id=?1
               AND status IN ('running','pending','claimed','waiting-for-approval'))",
            params![thread],
            |r| r.get(0),
        )?;
        if active {
            return Ok(Some("Target thread has an active automation run."));
        }
        let checked = self.automation_runs_to_check_for_stop()?;
        Ok(checked
            .iter()
            .any(|(_, run)| run["threadId"] == thread)
            .then_some("Target thread has a pending automation stop evaluation."))
    }

    pub fn disable_exhausted_automation(&self, id: &str) -> Result<bool, SqliteStoreError> {
        Ok(self.conn.execute("UPDATE automation_definitions SET enabled=0,next_run_at=NULL,disabled_reason='max-iterations',disabled_at=?2,updated_at=?2 WHERE automation_id=?1 AND enabled=1 AND iteration_count>=max_iterations",params![id,now_iso()])?>0)
    }

    pub fn create_automation_run(
        &self,
        run_id: &str,
        automation_id: &str,
        project_id: &str,
        thread_id: Option<&str>,
        occurrence: Option<(&str, &str, Option<&str>)>,
        status: &str,
        thread_create_command_id: Option<&str>,
        turn_start_command_id: Option<&str>,
        message_id: Option<&str>,
        permission_snapshot_json: &str,
    ) -> Result<Value, SqliteStoreError> {
        let now = now_iso();
        let tx = self.conn.unchecked_transaction()?;
        let mut scheduled_for = now.as_str();
        let trigger_type = if let Some((expected, slot, next)) = occurrence {
            scheduled_for = slot;
            let advanced=self.conn.execute("UPDATE automation_definitions SET next_run_at=?1,enabled=CASE WHEN ?1 IS NULL THEN 0 ELSE enabled END,disabled_reason=CASE WHEN ?1 IS NULL THEN 'schedule' ELSE disabled_reason END,disabled_at=CASE WHEN ?1 IS NULL THEN ?2 ELSE disabled_at END,updated_at=?2 WHERE automation_id=?3 AND next_run_at=?4 AND enabled=1 AND archived_at IS NULL AND (max_iterations IS NULL OR iteration_count<max_iterations) AND NOT EXISTS (SELECT 1 FROM automation_runs WHERE automation_id=?3 AND status IN ('running','pending','claimed','waiting-for-approval'))",params![next,now,automation_id,expected])?;
            if advanced != 1 {
                return Err(SqliteStoreError::Sqlite(
                    rusqlite::Error::QueryReturnedNoRows,
                ));
            }
            "scheduled"
        } else {
            "manual"
        };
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
               ?13, NULL, NULL, NULL, ?8, NULL,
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
                scheduled_for,
            ],
        )?;
        if status == "skipped" {
            let result = json!({"outcome":"no-findings","severity":"info","summary":"Scheduled occurrence was missed.","unread":false,"archivedAt":now});
            self.conn.execute(
                "UPDATE automation_runs SET result_json=?1,finished_at=?2 WHERE run_id=?3",
                params![result.to_string(), now, run_id],
            )?;
        } else {
            self.conn.execute(
                "UPDATE automation_definitions
             SET iteration_count = iteration_count + 1, updated_at = ?1
             WHERE automation_id = ?2",
                params![now, automation_id],
            )?;
        }
        tx.commit()?;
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
                format!(
                    "{AUTOMATION_RUN_SELECT} WHERE project_id = ?1 ORDER BY scheduled_for DESC, run_id DESC LIMIT 200"
                ),
                vec![pid],
            ),
            None => (
                format!(
                    "{AUTOMATION_RUN_SELECT} ORDER BY scheduled_for DESC, run_id DESC LIMIT 200"
                ),
                vec![],
            ),
        };
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(param_vec),
                decode_automation_run_row,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn automation_schedule_salt(&self) -> Result<String, SqliteStoreError> {
        self.conn.execute("INSERT OR IGNORE INTO automation_settings(setting_key,setting_value,updated_at) VALUES ('schedule-jitter-salt',lower(hex(randomblob(32))),?1)",[now_iso()])?;
        self.conn.query_row("SELECT setting_value FROM automation_settings WHERE setting_key='schedule-jitter-salt'",[],|r|r.get(0)).map_err(Into::into)
    }
    pub fn automation_turn_id(
        &self,
        thread: &str,
        message: &str,
    ) -> Result<Option<String>, SqliteStoreError> {
        self.conn.query_row("SELECT turn_id FROM projection_turns WHERE thread_id=?1 AND pending_message_id=?2 AND state='running'",params![thread,message],|r|r.get(0)).optional().map_err(Into::into)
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
        let result = json!({"outcome":"needs-attention","severity":"warning","summary":"Automation run was cancelled.","unread":true,"archivedAt":null});
        self.conn.execute(
            "UPDATE automation_runs SET status='cancelled',finished_at=?1,result_json=?2,updated_at=?1
            WHERE run_id=?3 AND status IN ('running','pending','claimed','waiting-for-approval')",
            params![now,result.to_string(),run_id])?;
        self.get_automation_run_json(run_id)
    }

    /// Only a run's own projected message can supply its terminal turn.
    pub fn settle_automation_turns(
        &self,
        thread: Option<&str>,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt=self.conn.prepare("SELECT r.run_id,t.turn_id,t.state,
            (SELECT substr(m.text,1,2000) FROM projection_thread_messages m WHERE m.thread_id=t.thread_id AND m.turn_id=t.turn_id AND m.role='assistant' ORDER BY m.rowid DESC LIMIT 1)
            FROM automation_runs r JOIN projection_turns t ON t.thread_id=r.thread_id AND t.pending_message_id=r.message_id
            WHERE r.status IN ('running','waiting-for-approval') AND (?1 IS NULL OR r.thread_id=?1)
            AND (r.turn_id IS NULL OR r.turn_id=t.turn_id) AND t.state IN ('completed','interrupted','error')")?;
        let rows = stmt
            .query_map([thread], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut changed = Vec::new();
        for (run, turn, state, text) in rows {
            let status = match state.as_str() {
                "completed" => "succeeded",
                "interrupted" => "interrupted",
                _ => "failed",
            };
            if let Some(row) =
                self.finish_automation_run(&run, Some(&turn), status, text.as_deref())?
            {
                changed.push(row);
            }
        }
        Ok(changed)
    }

    /// Runs at work longer than their automation allows.
    pub fn automation_runs_over_time(&self) -> Result<Vec<(Value, i64)>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT r.run_id, d.max_runtime_seconds FROM automation_runs r
             JOIN automation_definitions d ON d.automation_id = r.automation_id
             WHERE r.status IN ('running','waiting-for-approval')
               AND (julianday(?1) - julianday(r.started_at)) * 86400 >= d.max_runtime_seconds",
        )?;
        let found = stmt
            .query_map(params![now_iso()], |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut runs = Vec::new();
        for (id, limit) in found {
            runs.extend(self.get_automation_run_json(&id)?.map(|run| (run, limit)));
        }
        Ok(runs)
    }

    /// Ends the runs the previous server process left at work. One whose turn never started
    /// would otherwise hold back every later run of its automation. Returns how many ended.
    pub fn interrupt_abandoned_automation_runs(&self) -> Result<usize, SqliteStoreError> {
        let settled = self.settle_automation_turns(None)?.len();
        let mut stmt = self.conn.prepare(
            "SELECT run_id FROM automation_runs
             WHERE status IN ('running','pending','claimed','waiting-for-approval')",
        )?;
        let left = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for run in &left {
            let summary = "Automation run was interrupted during recovery.";
            self.conn.execute(
                "UPDATE automation_runs SET status='running'
                 WHERE run_id=?1 AND status IN ('pending','claimed')",
                params![run],
            )?;
            self.finish_automation_run(run, None, "interrupted", Some(summary))?;
        }
        Ok(settled + left.len())
    }

    /// Moves the run a turn belongs to between running and waiting for the user (TypeScript
    /// `reconcileThread`). Returns the run when its status changed.
    pub fn track_waiting_automation_run(
        &self,
        thread: &str,
        turn: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let found = self
            .conn
            .query_row(
                "SELECT r.run_id, r.status, r.result_json,
                   EXISTS (SELECT 1 FROM projection_pending_interactions i
                     WHERE i.thread_id=t.thread_id AND i.turn_id=t.turn_id
                     AND i.status IN ('pending','retryable'))
                 FROM automation_runs r JOIN projection_turns t
                   ON t.thread_id=r.thread_id AND t.pending_message_id=r.message_id
                 WHERE r.thread_id=?1 AND t.turn_id=?2
                 AND r.status IN ('running','waiting-for-approval')",
                params![thread, turn],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, bool>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((run, status, result, waits)) = found else {
            return Ok(None);
        };
        let next = if waits {
            "waiting-for-approval"
        } else {
            "running"
        };
        if status == next {
            return Ok(None);
        }
        // What the run already reported about itself stays.
        let reported = result.filter(|raw| !is_waiting_result(raw));
        let result = reported.or_else(|| {
            waits.then(|| {
                json!({"outcome":"needs-attention","severity":"warning","summary":WAITING_SUMMARY,"unread":true,"archivedAt":null}).to_string()
            })
        });
        self.conn.execute(
            "UPDATE automation_runs SET status=?1, turn_id=?2, result_json=?3, updated_at=?4 WHERE run_id=?5",
            params![next, turn, result, now_iso(), run],
        )?;
        self.get_automation_run_json(&run)
    }

    pub fn finish_automation_run(
        &self,
        run_id: &str,
        turn_id: Option<&str>,
        status: &str,
        summary: Option<&str>,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let now = now_iso();
        let summary = summary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(2000).collect::<String>());
        let result = match status {
            "succeeded" => {
                let (mode, policy, current): (String, String, Option<String>) = self
                    .conn
                    .query_row(
                        "SELECT d.mode, COALESCE(d.notification_policy, 'all'), r.result_json
                         FROM automation_runs r JOIN automation_definitions d
                           ON d.automation_id = r.automation_id
                         WHERE r.run_id = ?1",
                        params![run_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?
                    .unwrap_or_else(|| ("standalone".into(), "all".into(), None));
                let reported = current
                    .as_deref()
                    .filter(|raw| !is_waiting_result(raw))
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .filter(Value::is_object);
                succeeded_run_result(&mode, &policy, reported, summary.as_deref())
            }
            "interrupted" | "failed" => {
                json!({"outcome":"needs-attention","severity":if status=="failed"{"error"}else{"warning"},"summary":summary.as_deref().unwrap_or("Automation run needs attention."),"unread":true,"archivedAt":null})
            }
            _ => return Err(SqliteStoreError::Sqlite(rusqlite::Error::InvalidQuery)),
        };
        let tx = self.conn.unchecked_transaction()?;
        let updated=self.conn.execute("UPDATE automation_runs SET status=?1,turn_id=COALESCE(?2,turn_id),finished_at=?3,updated_at=?3,result_json=?4,error=?5 WHERE run_id=?6 AND status IN ('running','waiting-for-approval') AND (?2 IS NULL OR turn_id IS NULL OR turn_id=?2)",
        params![status,turn_id,now,result.to_string(),if status=="failed"{result["summary"].as_str()}else{None},run_id])?;
        if updated == 0 {
            return Ok(None);
        }
        if status != "interrupted" {
            self.conn.execute("UPDATE automation_definitions SET consecutive_failure_count=CASE WHEN ?1='failed' THEN consecutive_failure_count+1 ELSE 0 END,updated_at=?2 WHERE automation_id=(SELECT automation_id FROM automation_runs WHERE run_id=?3)",params![status,now,run_id])?;
            if status == "failed" {
                let stopped = self.conn.execute("UPDATE automation_definitions SET enabled=0,disabled_reason='failures',disabled_at=?1,next_run_at=NULL WHERE enabled=1 AND consecutive_failure_count>=stop_after_consecutive_failures AND automation_id=(SELECT automation_id FROM automation_runs WHERE run_id=?2)",params![now,run_id])?;
                if stopped > 0 {
                    let failures: i64 = self.conn.query_row(
                        "SELECT d.consecutive_failure_count FROM automation_definitions d
                         JOIN automation_runs r ON r.automation_id = d.automation_id
                         WHERE r.run_id = ?1",
                        params![run_id],
                        |r| r.get(0),
                    )?;
                    let mut result = result;
                    // Room for the notice within the 2,000 characters of a summary.
                    let said = result["summary"].as_str().unwrap_or_default();
                    let said: String = said.chars().take(1_900).collect();
                    result["summary"] = json!(format!(
                        "{said}\n\nAutomation was stopped after {failures} consecutive failed runs."
                    ));
                    self.conn.execute(
                        "UPDATE automation_runs SET result_json=?1 WHERE run_id=?2",
                        params![result.to_string(), run_id],
                    )?;
                }
            }
        }
        tx.commit()?;
        self.get_automation_run_json(run_id)
    }

    /// The unfinished run whose thread is `thread_id`, newest first (TypeScript
    /// `getRunByThreadId`).
    pub fn active_automation_run_for_thread(
        &self,
        thread_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let sql = format!(
            "{AUTOMATION_RUN_SELECT} WHERE thread_id = ?1
               AND status IN ('pending', 'claimed', 'running', 'waiting-for-approval')
             ORDER BY created_at DESC, run_id DESC LIMIT 1"
        );
        self.conn
            .query_row(&sql, params![thread_id], decode_automation_run_row)
            .optional()
            .map_err(Into::into)
    }

    /// The message a turn was started for, when the turn exists.
    pub fn turn_pending_message_id(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<Option<Option<String>>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT pending_message_id FROM projection_turns WHERE thread_id = ?1 AND turn_id = ?2",
                params![thread_id, turn_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Whether the conversation was summarized since the turn before `turn_id` began, by that
    /// turn or while the thread was idle.
    pub fn compacted_since_last_turn(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<bool, SqliteStoreError> {
        let found = self.conn.query_row(
            "SELECT EXISTS(
               SELECT 1 FROM projection_thread_activities
               WHERE thread_id = ?1 AND kind = 'context-compaction' AND tone != 'error'
                 AND COALESCE(json_extract(payload_json, '$.status'), '') NOT IN ('inProgress', 'started')
                 AND created_at >= (
                   SELECT requested_at FROM projection_turns
                   WHERE thread_id = ?1 AND turn_id IS NOT NULL AND turn_id != ?2
                   ORDER BY row_id DESC LIMIT 1
                 )
             )",
            params![thread_id, turn_id],
            |row| row.get(0),
        )?;
        Ok(found)
    }

    /// The latest successful run of each automation whose stop condition was not checked
    /// against it (TypeScript `listRunsNeedingCompletionEvaluation`, which read older runs too:
    /// only the last one says whether to go on). In every mode, unlike the view for heartbeats.
    pub fn automation_runs_to_check_for_stop(
        &self,
    ) -> Result<Vec<(Value, Value)>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT r.automation_id, r.run_id FROM automation_runs r
             JOIN automation_definitions d ON d.automation_id = r.automation_id
             WHERE r.status = 'succeeded' AND d.enabled = 1 AND d.archived_at IS NULL
               AND json_extract(d.completion_policy_json, '$.type') = 'ai-evaluated'
               AND json_type(r.result_json, '$.completionEvaluation') IS NULL
               AND (json_extract(r.permission_snapshot_json, '$.completionPolicyVersion')
                      = d.completion_policy_version
                    OR (json_type(r.permission_snapshot_json, '$.completionPolicyVersion') IS NULL
                        AND COALESCE(r.started_at, r.created_at)
                          > COALESCE(d.completion_policy_updated_at, d.updated_at)))
               AND r.run_id = (SELECT l.run_id FROM automation_runs l
                 WHERE l.automation_id = r.automation_id AND l.status = 'succeeded'
                 ORDER BY l.finished_at DESC, l.run_id DESC LIMIT 1)
             ORDER BY r.finished_at, r.run_id LIMIT 100",
        )?;
        let found = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut due = Vec::new();
        for (automation, run) in found {
            let definition = self.get_automation_json(&automation)?;
            if let (Some(definition), Some(run)) = (definition, self.get_automation_run_json(&run)?)
            {
                due.push((definition, run));
            }
        }
        Ok(due)
    }

    /// Saves what the stop check of a run found, and turns its automation off when it says
    /// stop. An automation the user changed meanwhile keeps running. Returns the run, and
    /// whether the automation stopped.
    pub fn record_automation_stop_check(
        &self,
        definition: &Value,
        run_id: &str,
        evaluation: &Value,
        failed: bool,
    ) -> Result<Option<(Value, bool)>, SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let id = definition["id"].as_str().unwrap_or_default();
        let Some(run) = self.get_automation_run_json(run_id)? else {
            return Ok(None);
        };
        let now = now_iso();
        let current = self.get_automation_json(id)?.unwrap_or(Value::Null);
        let same = current["enabled"] == true
            && current["archivedAt"].is_null()
            && ["completionPolicyVersion", "prompt"]
                .iter()
                .all(|key| current[*key] == definition[*key]);
        let mut evaluation = evaluation.clone();
        if !same {
            evaluation["stopMatched"] = json!(false);
            evaluation["reason"] = json!(
                "Stop check ignored because the automation changed before evaluation finished."
            );
        }
        let threshold = current["completionPolicy"]["confidenceThreshold"]
            .as_f64()
            .unwrap_or(1.0);
        let confident = evaluation["confidence"].as_f64().unwrap_or(0.0) >= threshold;
        let stops = evaluation["stopMatched"] == true && confident;
        if stops {
            self.conn.execute(
                "UPDATE automation_definitions SET enabled=0, next_run_at=NULL,
                   disabled_reason='completion', disabled_at=?2, updated_at=?2
                 WHERE automation_id=?1",
                params![id, now],
            )?;
        }
        let mut result = match run["result"].is_object() {
            true => run["result"].clone(),
            false => json!({"outcome":"unknown","unread":true,"archivedAt":null}),
        };
        let reason = evaluation["reason"].as_str().unwrap_or_default();
        result["summary"] = match stops {
            true => json!(format!("Stopped: {reason}")),
            false => json!(reason),
        };
        if stops {
            result["outcome"] = json!("no-findings");
            result["severity"] = json!("info");
        } else if failed && same {
            result["severity"] = json!("warning");
        }
        result["completionEvaluation"] = evaluation;
        let saved = self.set_automation_run_result(run_id, &result)?;
        tx.commit()?;
        Ok(saved.map(|run| (run, stops)))
    }

    /// Replaces a run's result (TypeScript `markRunResult`).
    pub fn set_automation_run_result(
        &self,
        run_id: &str,
        result: &Value,
    ) -> Result<Option<Value>, SqliteStoreError> {
        self.conn.execute(
            "UPDATE automation_runs SET result_json = ?1, updated_at = ?2 WHERE run_id = ?3",
            params![result.to_string(), now_iso(), run_id],
        )?;
        self.get_automation_run_json(run_id)
    }

    /// An automation's most recent runs (TypeScript `listRunsForDefinition`).
    /// When the automation's latest finished run ended (TypeScript
    /// `getLatestFinishedRunForDefinition`).
    pub fn latest_finished_automation_run_at(
        &self,
        automation_id: &str,
    ) -> Result<Option<String>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT COALESCE(finished_at, started_at) FROM automation_runs
                 WHERE automation_id = ?1 AND finished_at IS NOT NULL
                 ORDER BY finished_at DESC, run_id DESC LIMIT 1",
                params![automation_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_automation_runs_for_definition(
        &self,
        automation_id: &str,
        limit: usize,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let sql = format!(
            "{AUTOMATION_RUN_SELECT} WHERE automation_id = ?1
             ORDER BY scheduled_for DESC, run_id DESC LIMIT ?2"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(
                params![automation_id, i64::try_from(limit).unwrap_or(i64::MAX)],
                decode_automation_run_row,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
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
// Signed ledger (sha256 hash chain + Ed25519 signatures, as the TypeScript server writes it)
// ---------------------------------------------------------------------------

/// Hash of an empty chain: the `prevHash` of the first event.
pub const LEDGER_GENESIS_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";
/// Secret file name the TypeScript server keeps the ledger seed in (`<stateDir>/secrets`).
pub const LEDGER_SIGNING_SEED_FILE: &str = "ledger-ed25519-seed.bin";
/// DER prefix that wraps a raw 32-byte Ed25519 public key as an SPKI structure.
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Ed25519 key that signs ledger event hashes. The seed is shared with the TypeScript server,
/// so a ledger written by either server verifies under the other.
pub struct LedgerSigner {
    key_pair: ring::signature::Ed25519KeyPair,
}

impl std::fmt::Debug for LedgerSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LedgerSigner").finish_non_exhaustive()
    }
}

impl LedgerSigner {
    pub fn from_seed(seed: &[u8]) -> Result<Self, String> {
        ring::signature::Ed25519KeyPair::from_seed_unchecked(seed)
            .map(|key_pair| Self { key_pair })
            .map_err(|_| "Invalid ledger signing seed.".to_string())
    }

    /// Loads `<secrets_dir>/ledger-ed25519-seed.bin`, creating a random 32-byte seed on first use
    /// (same file and format as the TypeScript `ServerSecretStore.getOrCreateRandom`).
    pub fn load_or_create(secrets_dir: &std::path::Path) -> Result<Self, String> {
        let path = secrets_dir.join(LEDGER_SIGNING_SEED_FILE);
        match std::fs::read(&path) {
            Ok(seed) => return Self::from_seed(&seed),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("Failed to read secret ledger-ed25519-seed: {err}")),
        }
        std::fs::create_dir_all(secrets_dir)
            .map_err(|err| format!("Failed to create secrets directory: {err}"))?;
        let mut seed = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut seed)
            .map_err(|_| "Failed to generate the ledger signing seed.".to_string())?;
        let tmp = secrets_dir.join(format!(
            "{LEDGER_SIGNING_SEED_FILE}.{}.tmp",
            uuid::Uuid::new_v4()
        ));
        write_secret_file(&tmp, &seed)
            .and_then(|()| std::fs::rename(&tmp, &path))
            .map_err(|err| {
                let _ = std::fs::remove_file(&tmp);
                format!("Failed to persist secret ledger-ed25519-seed: {err}")
            })?;
        Self::from_seed(&seed)
    }

    fn public_key_bytes(&self) -> &[u8] {
        ring::signature::KeyPair::public_key(&self.key_pair).as_ref()
    }

    /// SPKI PEM of the public key, matching Node's `publicKey.export({ type: "spki", format: "pem" })`.
    pub fn public_key_pem(&self) -> String {
        use base64::Engine as _;
        let mut der = ED25519_SPKI_PREFIX.to_vec();
        der.extend_from_slice(self.public_key_bytes());
        let body = base64::engine::general_purpose::STANDARD.encode(der);
        format!("-----BEGIN PUBLIC KEY-----\n{body}\n-----END PUBLIC KEY-----\n")
    }

    /// Base64 Ed25519 signature over the raw bytes of a hex event hash.
    pub fn sign_hash(&self, hash_hex: &str) -> String {
        use base64::Engine as _;
        let bytes = hex::decode(hash_hex).unwrap_or_else(|_| hash_hex.as_bytes().to_vec());
        base64::engine::general_purpose::STANDARD.encode(self.key_pair.sign(&bytes).as_ref())
    }

    pub fn verify_hash(&self, hash_hex: &str, sig_b64: &str) -> bool {
        use base64::Engine as _;
        let (Ok(bytes), Ok(sig)) = (
            hex::decode(hash_hex),
            base64::engine::general_purpose::STANDARD.decode(sig_b64),
        ) else {
            return false;
        };
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, self.public_key_bytes())
            .verify(&bytes, &sig)
            .is_ok()
    }
}

fn write_secret_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// `sha256(prevHash + "\n" + canonicalJson({ts, kind, actor, flowId, nodeId, payload}))`,
/// the TypeScript `ledgerEventHash`.
pub fn ledger_event_hash(
    prev_hash: &str,
    ts: &str,
    kind: &str,
    actor: &str,
    flow_id: Option<&str>,
    node_id: Option<&str>,
    payload: &Value,
) -> String {
    let body = crate::repo::canonical_json(&json!({
        "ts": ts,
        "kind": kind,
        "actor": actor,
        "flowId": flow_id,
        "nodeId": node_id,
        "payload": payload,
    }));
    sha256_hex(&format!("{prev_hash}\n{body}"))
}

impl SqliteStore {
    /// Appends one hash-chained, Ed25519-signed event (TypeScript `Ledger.append`).
    pub fn append_signed_ledger_event(
        &self,
        signer: &LedgerSigner,
        kind: &str,
        actor: &str,
        flow_id: Option<&str>,
        node_id: Option<&str>,
        payload: &Value,
    ) -> Result<i64, SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let prev_hash: String = tx
            .query_row(
                "SELECT hash FROM ledger_events ORDER BY seq DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_else(|| LEDGER_GENESIS_HASH.to_string());
        let ts = now_iso();
        let hash = ledger_event_hash(&prev_hash, &ts, kind, actor, flow_id, node_id, payload);
        let sig = signer.sign_hash(&hash);
        tx.execute(
            "INSERT INTO ledger_events (ts, kind, actor, flow_id, node_id, payload_json, prev_hash, hash, sig)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![ts, kind, actor, flow_id, node_id, payload.to_string(), prev_hash, hash, sig],
        )?;
        let seq = tx.last_insert_rowid();
        tx.commit()?;
        Ok(seq)
    }

    /// Re-checks the whole chain: each `prevHash`, each recomputed hash, and each Ed25519
    /// signature (TypeScript `Ledger.verify`). Returns `(intact, count, brokenAtSeq)`; a broken
    /// chain reports the total event count, an intact one the number verified.
    ///
    /// Events written by earlier Rust builds (pipe-joined hash, unsigned digest in `sig`) are
    /// accepted only as a prefix before the first signed event, so upgrading does not report an
    /// old ledger as broken while every signed event stays tamper-evident.
    pub fn verify_signed_ledger(
        &self,
        signer: &LedgerSigner,
    ) -> Result<(bool, usize, Option<i64>), SqliteStoreError> {
        let total: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM ledger_events", [], |r| r.get(0))?;
        let total = usize::try_from(total).unwrap_or(0);
        let mut stmt = self.conn.prepare(
            "SELECT seq, ts, kind, actor, flow_id, node_id, payload_json, prev_hash, hash, sig
             FROM ledger_events ORDER BY seq ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut expected_prev = LEDGER_GENESIS_HASH.to_string();
        let mut count = 0usize;
        let mut seen_signed = false;
        while let Some(r) = rows.next()? {
            let seq: i64 = r.get(0)?;
            let ts: String = r.get(1)?;
            let kind: String = r.get(2)?;
            let actor: String = r.get(3)?;
            let flow_id: Option<String> = r.get(4)?;
            let node_id: Option<String> = r.get(5)?;
            let payload_json: String = r.get(6)?;
            let prev_hash: String = r.get(7)?;
            let hash: String = r.get(8)?;
            let sig: String = r.get(9)?;
            let payload = serde_json::from_str::<Value>(&payload_json).unwrap_or(Value::Null);
            let signed_ok = prev_hash == expected_prev
                && ledger_event_hash(
                    &prev_hash,
                    &ts,
                    &kind,
                    &actor,
                    flow_id.as_deref(),
                    node_id.as_deref(),
                    &payload,
                ) == hash
                && signer.verify_hash(&hash, &sig);
            let legacy_ok = !signed_ok
                && !seen_signed
                && prev_hash == expected_prev
                && sha256_hex(&format!("{prev_hash}|{ts}|{kind}|{actor}|{payload_json}")) == hash
                && sha256_hex(&format!("saint-sig|{hash}")) == sig;
            count += 1;
            if !signed_ok && !legacy_ok {
                return Ok((false, total.max(count), Some(seq)));
            }
            seen_signed |= signed_ok;
            expected_prev = hash;
        }
        Ok((true, count, None))
    }

    /// JSONL export whose header names the signing scheme and public key
    /// (TypeScript `Ledger.exportJsonl`).
    pub fn export_signed_ledger_jsonl(
        &self,
        signer: &LedgerSigner,
    ) -> Result<String, SqliteStoreError> {
        let jsonl = self.export_ledger_jsonl()?;
        let header = serde_json::to_string(&LedgerExportHeader {
            kind: "ledger.header",
            algorithm: "sha256+ed25519",
            public_key_pem: Some(signer.public_key_pem()),
        })
        .unwrap_or_else(|_| r#"{"kind":"ledger.header","algorithm":"sha256+ed25519"}"#.to_string());
        Ok(match jsonl.split_once('\n') {
            Some((_, events)) => format!("{header}\n{events}"),
            None => header,
        })
    }
}

// ---------------------------------------------------------------------------
// Ledger export & content-addressed handles
// ---------------------------------------------------------------------------

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LedgerExportHeader {
    kind: &'static str,
    algorithm: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    public_key_pem: Option<String>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LedgerExportLine {
    seq: i64,
    ts: String,
    kind: String,
    actor: String,
    flow_id: Option<String>,
    node_id: Option<String>,
    payload: Value,
    prev_hash: String,
    hash: String,
    sig: String,
}

impl SqliteStore {
    pub fn export_ledger_jsonl(&self) -> Result<String, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, ts, kind, actor, flow_id, node_id, payload_json, prev_hash, hash, sig
             FROM ledger_events ORDER BY seq ASC",
        )?;
        // Structs keep TypeScript's key order (`Ledger.exportJsonl`), which a JSON map would sort.
        let header = serde_json::to_string(&LedgerExportHeader {
            kind: "ledger.header",
            algorithm: "sha256",
            public_key_pem: None,
        })
        .unwrap_or_else(|_| r#"{"kind":"ledger.header","algorithm":"sha256"}"#.to_string());
        let mut lines = vec![header];
        let rows = stmt.query_map([], |r| {
            Ok(LedgerExportLine {
                seq: r.get(0)?,
                ts: r.get(1)?,
                kind: r.get(2)?,
                actor: r.get(3)?,
                flow_id: r.get(4)?,
                node_id: r.get(5)?,
                payload: serde_json::from_str::<Value>(&r.get::<_, String>(6)?)
                    .unwrap_or(Value::Null),
                prev_hash: r.get(7)?,
                hash: r.get(8)?,
                sig: r.get(9)?,
            })
        })?;
        for row in rows {
            if let Ok(line) = serde_json::to_string(&row?) {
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
        let compressed = encoder
            .finish()
            .unwrap_or_else(|_| content.as_bytes().to_vec());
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
        let text = if GzDecoder::new(blob.as_slice())
            .read_to_string(&mut decoded)
            .is_ok()
        {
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
        let run = self
            .conn
            .query_row(
                "SELECT record_json FROM flow_runs WHERE flow_id = ?1",
                params![flow_id],
                crate::repo::flow_record,
            )
            .optional()?;
        let Some(run) = run else {
            return Ok(None);
        };
        let mut node_stmt = self.conn.prepare(
            "SELECT record_json FROM flow_nodes WHERE flow_id = ?1 ORDER BY node_id ASC",
        )?;
        let nodes = node_stmt
            .query_map(params![flow_id], crate::repo::flow_record)?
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

    /// A turn's state, if the turn exists (TypeScript `getManyWaitSnapshot`).
    pub fn projection_turn_state(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<Option<String>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT state FROM projection_turns WHERE thread_id = ?1 AND turn_id = ?2",
                params![thread_id, turn_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// The flow and step whose thread is `thread_id` (TypeScript `findNodeByThread`).
    pub fn flow_node_for_thread(
        &self,
        thread_id: &str,
    ) -> Result<Option<(String, String)>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT flow_id, node_id FROM flow_nodes WHERE thread_id = ?1 LIMIT 1",
                params![thread_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(Into::into)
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
                status_reason
                    .map(|s| Value::String(s.to_string()))
                    .unwrap_or(Value::Null),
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
        let tx = self.conn.unchecked_transaction()?;
        let now = now_iso();
        let caps_json = serde_json::to_string(capabilities).unwrap_or_else(|_| "[]".to_string());
        tx.execute(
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
                tx.execute(
                    "INSERT OR IGNORE INTO external_mcp_integration_projects (integration_id, project_id)
                     VALUES (?1, ?2)",
                    params![integration_id, pid],
                )?;
            }
        }
        tx.execute(
            "INSERT INTO external_mcp_pairing_codes (pairing_hash, integration_id, created_at, expires_at, consumed_at)
             VALUES (?1, ?2, ?3, ?4, NULL)",
            params![pairing_hash, integration_id, now, pairing_expires_at],
        )?;
        let created = self
            .get_external_mcp_integration_record(integration_id)?
            .ok_or_else(|| SqliteStoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))?;
        tx.commit()?;
        Ok(created)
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
        let tx = self.conn.unchecked_transaction()?;
        let now = now_iso();
        tx.execute(
            "DELETE FROM external_mcp_pairing_codes WHERE integration_id = ?1",
            params![integration_id],
        )?;
        let changed = tx.execute(
            "UPDATE external_mcp_integrations
             SET revoked_at = ?1, credential_hash = NULL
             WHERE integration_id = ?2 AND revoked_at IS NULL",
            params![now, integration_id],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn refresh_external_mcp_pairing_code(
        &self,
        integration_id: &str,
        pairing_hash: &str,
        pairing_expires_at: &str,
    ) -> Result<Option<ExternalMcpIntegrationRecord>, SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let Some(record) = self.get_external_mcp_integration_record(integration_id)? else {
            return Ok(None);
        };
        if record.revoked_at.is_some() {
            return Ok(None);
        }
        let now = now_iso();
        tx.execute(
            "DELETE FROM external_mcp_pairing_codes WHERE integration_id = ?1",
            params![integration_id],
        )?;
        tx.execute(
            "INSERT INTO external_mcp_pairing_codes (pairing_hash, integration_id, created_at, expires_at, consumed_at)
             VALUES (?1, ?2, ?3, ?4, NULL)",
            params![pairing_hash, integration_id, now, pairing_expires_at],
        )?;
        tx.commit()?;
        Ok(Some(record))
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

    pub fn get_thread_session_status(
        &self,
        thread_id: &str,
    ) -> Result<Option<String>, SqliteStoreError> {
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
// Thread diagnostics: bounded newest-first pages of the three evidence sources
// (TypeScript `OrchestrationEventStore.readThreadEvents`,
// `ProviderRuntimeEventRepository.readThreadEvents` and `ThreadDiagnosticsQuery`).
// ---------------------------------------------------------------------------

/// `AND column IN (?, ?, ...)` for a non-empty filter, numbered from `first`.
fn in_filter(column: &str, values: &[String], first: usize) -> String {
    if values.is_empty() {
        return String::new();
    }
    let marks: Vec<String> = (0..values.len())
        .map(|i| format!("?{}", first + i))
        .collect();
    format!("AND {column} IN ({})", marks.join(", "))
}

/// One page request: rows at or below `through`, below `before` when given, newest first.
pub struct DiagnosticPageQuery<'a> {
    pub thread_id: &'a str,
    pub through_inclusive: i64,
    pub before_exclusive: Option<i64>,
    pub limit: usize,
    pub turn_id: Option<&'a str>,
    pub types: &'a [String],
}

impl SqliteStore {
    /// TypeScript `getThreadHighWaterSequence`.
    pub fn thread_event_high_water(&self, thread_id: &str) -> Result<i64, SqliteStoreError> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events
             WHERE aggregate_kind = 'thread' AND stream_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )?)
    }

    /// TypeScript `readThreadEvents`: journal rows with their decoded payload, newest first.
    pub fn read_thread_events_page(
        &self,
        query: &DiagnosticPageQuery<'_>,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        if query.limit == 0 {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT sequence, event_id, event_type, occurred_at, command_id, causation_event_id,
                    correlation_id, payload_json
             FROM orchestration_events
             WHERE aggregate_kind = 'thread' AND stream_id = ?1
               AND sequence <= ?2 AND sequence < ?3
               {}
             ORDER BY sequence DESC
             LIMIT ?4",
            in_filter("event_type", query.types, 5)
        );
        let mut values: Vec<rusqlite::types::Value> = vec![
            query.thread_id.to_string().into(),
            query.through_inclusive.max(0).into(),
            query.before_exclusive.unwrap_or(i64::MAX).max(0).into(),
            (query.limit as i64).into(),
        ];
        values.extend(query.types.iter().map(|t| t.clone().into()));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(values), |r| {
                Ok(json!({
                    "sequence": r.get::<_, i64>(0)?,
                    "eventId": r.get::<_, String>(1)?,
                    "type": r.get::<_, String>(2)?,
                    "occurredAt": r.get::<_, String>(3)?,
                    "commandId": r.get::<_, Option<String>>(4)?,
                    "causationEventId": r.get::<_, Option<String>>(5)?,
                    "correlationId": r.get::<_, Option<String>>(6)?,
                    "payload": serde_json::from_str::<Value>(&r.get::<_, String>(7)?)
                        .unwrap_or(Value::Null),
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// TypeScript `ProviderRuntimeEventRepository.getThreadCoverage`:
    /// `(retainedCount, oldestSequence, highWaterSequence)`.
    pub fn runtime_event_coverage(
        &self,
        thread_id: &str,
    ) -> Result<(i64, Option<i64>, i64), SqliteStoreError> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*), MIN(sequence), COALESCE(MAX(sequence), 0)
             FROM provider_runtime_events WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?)
    }

    /// TypeScript `ProviderRuntimeEventRepository.readThreadEvents`:
    /// `(sequence, event)` newest first, at most 201 rows.
    pub fn read_runtime_events_page(
        &self,
        query: &DiagnosticPageQuery<'_>,
    ) -> Result<Vec<(i64, Value)>, SqliteStoreError> {
        let sql = format!(
            "SELECT sequence, event_json FROM provider_runtime_events
             WHERE thread_id = ?1 AND sequence <= ?2 AND sequence < ?3
               AND (?4 IS NULL OR turn_id = ?4)
               {}
             ORDER BY sequence DESC
             LIMIT ?5",
            in_filter("event_type", query.types, 6)
        );
        let mut values: Vec<rusqlite::types::Value> = vec![
            query.thread_id.to_string().into(),
            query.through_inclusive.into(),
            query.before_exclusive.unwrap_or(i64::MAX).into(),
            query.turn_id.map(ToString::to_string).into(),
            (query.limit.clamp(1, 201) as i64).into(),
        ];
        values.extend(query.types.iter().map(|t| t.clone().into()));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(values), |r| {
                let event =
                    serde_json::from_str::<Value>(&r.get::<_, String>(1)?).unwrap_or(Value::Null);
                Ok((r.get::<_, i64>(0)?, event))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// TypeScript `ThreadDiagnosticsQuery.getActivityCoverage`: `(highWaterSequence, unsequencedCount)`.
    pub fn activity_coverage(&self, thread_id: &str) -> Result<(i64, i64), SqliteStoreError> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(sequence), 0),
                    COALESCE(SUM(CASE WHEN sequence IS NULL THEN 1 ELSE 0 END), 0)
             FROM projection_thread_activities WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    /// TypeScript `ThreadDiagnosticsQuery.listOperationalDiagnostics`: newest first.
    pub fn list_operational_diagnostics(
        &self,
        thread_id: &str,
        limit: usize,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT sequence, thread_id, source, diagnostic_kind, severity, code, detail_json,
                    occurred_at
             FROM operational_diagnostics
             WHERE thread_id = ?1
             ORDER BY sequence DESC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![thread_id, limit as i64], |r| {
                Ok(json!({
                    "sequence": r.get::<_, i64>(0)?,
                    "threadId": r.get::<_, Option<String>>(1)?,
                    "source": r.get::<_, String>(2)?,
                    "kind": r.get::<_, String>(3)?,
                    "severity": r.get::<_, String>(4)?,
                    "code": r.get::<_, Option<String>>(5)?,
                    "detail": serde_json::from_str::<Value>(&r.get::<_, String>(6)?)
                        .unwrap_or_else(|_| {
                            json!({ "unavailable": "Stored diagnostic JSON could not be decoded." })
                        }),
                    "occurredAt": r.get::<_, String>(7)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// TypeScript `ThreadDiagnosticsQuery.listActivities`: sequenced activities, newest first.
    pub fn read_activities_page(
        &self,
        query: &DiagnosticPageQuery<'_>,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let sql = format!(
            "SELECT activity_id, turn_id, tone, kind, summary, payload_json, sequence, created_at
             FROM projection_thread_activities
             WHERE thread_id = ?1 AND sequence IS NOT NULL
               AND sequence <= ?2 AND sequence < ?3
               AND (?4 IS NULL OR turn_id = ?4)
               {}
             ORDER BY sequence DESC
             LIMIT ?5",
            in_filter("kind", query.types, 6)
        );
        let mut values: Vec<rusqlite::types::Value> = vec![
            query.thread_id.to_string().into(),
            query.through_inclusive.into(),
            query.before_exclusive.unwrap_or(i64::MAX).into(),
            query.turn_id.map(ToString::to_string).into(),
            (query.limit as i64).into(),
        ];
        values.extend(query.types.iter().map(|t| t.clone().into()));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(values), |r| {
                Ok(json!({
                    "activityId": r.get::<_, String>(0)?,
                    "turnId": r.get::<_, Option<String>>(1)?,
                    "tone": r.get::<_, String>(2)?,
                    "kind": r.get::<_, String>(3)?,
                    "summary": r.get::<_, String>(4)?,
                    "payload": r
                        .get::<_, Option<String>>(5)?
                        .map_or(Value::Null, |text| {
                            serde_json::from_str::<Value>(&text).unwrap_or_else(|_| {
                                json!({ "unavailable": "Stored diagnostic JSON could not be decoded." })
                            })
                        }),
                    "sequence": r.get::<_, i64>(6)?,
                    "createdAt": r.get::<_, String>(7)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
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
    fn a_summary_counts_until_the_next_turn_has_begun() {
        let store = open_migrated();
        let turn = |id: &str, at: &str| {
            store
                .upsert_projection_turn("t", id, None, None, "completed", at, None, None, None, None, None, "[]")
                .unwrap();
        };
        let summary = |id: &str, status: &str, at: &str| {
            let payload = json!({ "status": status }).to_string();
            store
                .insert_thread_activity(id, "t", None, "info", "context-compaction", "s", &payload, None, at)
                .unwrap();
        };
        let asks = |turn: &str| store.compacted_since_last_turn("t", turn).unwrap();
        assert!(!asks("one"));
        turn("one", "2026-01-01T00:00:01.000Z");
        summary("a", "inProgress", "2026-01-01T00:00:02.000Z");
        assert!(!asks("two"), "it is not done yet");
        summary("b", "completed", "2026-01-01T00:00:03.000Z");
        assert!(asks("two"));
        turn("two", "2026-01-01T00:00:04.000Z");
        assert!(asks("two"), "the turn's own row changes nothing");
        assert!(!asks("three"));
    }

    #[test]
    fn a_succeeded_run_keeps_its_report_and_only_loops_stay_quiet() {
        let reported = super::succeeded_run_result(
            "standalone",
            "all",
            Some(json!({ "decision": "silent", "title": "T", "summary": "kept" })),
            Some("assistant"),
        );
        assert_eq!(reported["decision"], "silent");
        assert_eq!(reported["unread"], false);
        assert_eq!(reported["title"], "T");
        assert_eq!(reported["summary"], "kept");
        assert_eq!(reported["outcome"], "unknown");

        let fresh = super::succeeded_run_result("standalone", "all", None, None);
        assert_eq!(fresh["decision"], "notify");
        assert_eq!(fresh["unread"], true);
        assert_eq!(fresh["summary"], Value::Null);

        let quiet_loop = super::succeeded_run_result("heartbeat", "all", None, Some("  "));
        assert_eq!(quiet_loop["decision"], "silent");
        assert_eq!(quiet_loop["summary"], Value::Null);

        let loud_loop = super::succeeded_run_result(
            "dedicated",
            "failed-runs-only",
            None,
            Some(&format!("  {}  ", "x".repeat(2_100))),
        );
        assert_eq!(loud_loop["decision"], "notify");
        assert_eq!(loud_loop["unread"], false);
        assert_eq!(loud_loop["summary"].as_str().unwrap().len(), 2_000);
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
        // Matches the TypeScript server: a new definition starts at completion policy v1.
        assert_eq!(created["completionPolicyVersion"], 1);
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
                None,
                "running",
                None,
                None,
                None,
                &perm.to_string(),
            )
            .expect("create run");
        assert_eq!(run["status"], "running");
        // A manual run is not leased by a scheduler claim, so claim fields stay empty.
        assert!(run["claimedBy"].is_null());
        assert!(run["claimedAt"].is_null());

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
        assert_eq!(cancelled["result"]["severity"], "warning");
        assert_eq!(cancelled["result"]["unread"], true);
        assert!(cancelled["result"]["archivedAt"].is_null());
        assert!(
            store
                .finish_automation_run("run-1", None, "failed", Some("late"))
                .unwrap()
                .is_none()
        );

        let due = "2026-01-01T00:00:00.000Z";
        let next = "2026-01-01T00:01:00.000Z";
        store.conn.execute("UPDATE automation_definitions SET enabled=1,next_run_at=?1 WHERE automation_id='auto-1'",[due]).unwrap();
        let claim = |id: &str| {
            store.create_automation_run(
                id,
                "auto-1",
                "proj-1",
                Some("scheduled-thread"),
                Some((due, due, Some(next))),
                "running",
                None,
                None,
                Some("own-message"),
                &perm.to_string(),
            )
        };
        let scheduled = claim("scheduled").unwrap();
        assert_eq!(scheduled["scheduledFor"], due);
        assert_eq!(scheduled["trigger"]["type"], "scheduled");
        assert!(claim("duplicate").is_err());
        let record = |turn: &str, msg: &str| {
            store
                .upsert_projection_turn(
                    "scheduled-thread",
                    turn,
                    Some(msg),
                    None,
                    "completed",
                    due,
                    Some(due),
                    Some(next),
                    None,
                    None,
                    None,
                    "[]",
                )
                .unwrap()
        };
        record("foreign", "another-message");
        assert!(store.settle_automation_turns(None).unwrap().is_empty());
        let asks = |status: &str| {
            store
                .record_interaction(
                    "scheduled-thread",
                    "own",
                    "approval",
                    "r",
                    status,
                    None,
                    None,
                )
                .unwrap()
        };
        let mut waits = Vec::new();
        for status in ["pending", "responding"] {
            store
                .upsert_projection_turn(
                    "scheduled-thread",
                    "own",
                    Some("own-message"),
                    None,
                    "running",
                    due,
                    Some(due),
                    None,
                    None,
                    None,
                    None,
                    "[]",
                )
                .unwrap();
            assert!(asks(status));
            let track = || store.track_waiting_automation_run("scheduled-thread", "own");
            waits.push(track().unwrap().expect("status changed"));
            assert!(track().unwrap().is_none());
        }
        assert_eq!(waits[0]["status"], "waiting-for-approval");
        assert_eq!(waits[0]["result"]["outcome"], "needs-attention");
        assert_eq!(waits[1]["status"], "running");
        assert!(waits[1]["result"].is_null());
        record("own", "own-message");
        let done = store
            .settle_automation_turns(Some("scheduled-thread"))
            .unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0]["turnId"], "own");
        assert_eq!(done[0]["status"], "succeeded");
        assert_eq!(
            store.cancel_automation_run("scheduled").unwrap().unwrap()["status"],
            "succeeded"
        );
        assert!(claim("duplicate-after-completion").is_err());
        assert_eq!(
            store.get_automation_json("auto-1").unwrap().unwrap()["nextRunAt"],
            next
        );

        let mem = store
            .upsert_automation_memory("auto-1", "remembered fact")
            .expect("upsert memory");
        assert_eq!(mem["content"], "remembered fact");
        assert_eq!(
            store
                .get_automation_memory_json("auto-1")
                .expect("get")
                .expect("some")["content"],
            "remembered fact"
        );
    }

    #[test]
    fn signed_ledger_chains_signs_verifies_and_detects_tampering() {
        let store = open_migrated();
        assert_eq!(
            ledger_event_hash(
                LEDGER_GENESIS_HASH,
                "2026-01-02T03:04:05.000Z",
                "node.started",
                "saint",
                Some("flow-1"),
                Some("plan"),
                &json!({ "threadId": "t-1", "attempt": 1 }),
            ),
            "860b85e6b253c8229a5f1f2baf353dc1c60cb87a9b5488d1c8c698e0cd6e28dc",
            "TypeScript ledgerEventHash parity"
        );
        let signer = LedgerSigner::from_seed(&[7u8; 32]).expect("signer");
        // Byte-for-byte what Node's crypto produces for the same seed (Ed25519 is deterministic).
        assert_eq!(
            signer.public_key_pem(),
            "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA6kpsY+KcUgq+9VB7Ey7F+ZVHdq6+vnuSQh7qaRRG0iw=\n-----END PUBLIC KEY-----\n"
        );
        assert_eq!(
            signer.sign_hash("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            "wRRYRztVO7oyG2mewxt3nq6S6Co/bZB6AmPcgz7WmlcHmlmqXv63ikZ3fF9xD1rWiKw8Bqouh4hQdThWsgrnAw=="
        );
        // A ledger written by an earlier Rust build stays valid as a prefix.
        store
            .append_ledger_event("flow.started", "user", Some("flow-0"), None, "{}")
            .expect("legacy append");
        for (kind, node) in [
            ("flow.started", None),
            ("node.started", Some("plan")),
            ("flow.paused", None),
        ] {
            store
                .append_signed_ledger_event(
                    &signer,
                    kind,
                    "saint",
                    Some("flow-1"),
                    node,
                    &json!({ "attempt": 1 }),
                )
                .expect("signed append");
        }
        assert_eq!(
            store.verify_signed_ledger(&signer).unwrap(),
            (true, 4, None)
        );

        // Another key does not verify the signed events.
        let other = LedgerSigner::from_seed(&[8u8; 32]).unwrap();
        assert_eq!(
            store.verify_signed_ledger(&other).unwrap(),
            (false, 4, Some(2))
        );

        // An unsigned legacy-format event after a signed one breaks the chain.
        store
            .append_ledger_event("flow.cancelled", "user", Some("flow-1"), None, "{}")
            .unwrap();
        assert_eq!(
            store.verify_signed_ledger(&signer).unwrap(),
            (false, 5, Some(5))
        );

        let jsonl = store.export_signed_ledger_jsonl(&signer).unwrap();
        // Same key order as the TypeScript export.
        assert!(jsonl.starts_with(
            r#"{"kind":"ledger.header","algorithm":"sha256+ed25519","publicKeyPem":"#
        ));
        let first_event = jsonl.lines().nth(1).unwrap();
        assert!(first_event.starts_with(r#"{"seq":1,"ts":""#));
        let header: Value = serde_json::from_str(jsonl.lines().next().unwrap()).unwrap();
        assert_eq!(header["algorithm"], "sha256+ed25519");
        let pem = header["publicKeyPem"].as_str().unwrap();
        assert!(pem.starts_with("-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA"));
        assert!(pem.ends_with("-----END PUBLIC KEY-----\n"));
        assert_eq!(jsonl.lines().count(), 6);
        let second: Value = serde_json::from_str(jsonl.lines().nth(2).unwrap()).unwrap();
        assert_eq!(second["prevHash"].as_str().unwrap().len(), 64);
        assert!(signer.verify_hash(
            second["hash"].as_str().unwrap(),
            second["sig"].as_str().unwrap()
        ));
    }

    #[test]
    fn ledger_signing_seed_is_created_once_and_reused() {
        let dir = std::env::temp_dir().join(format!("saint-ledger-seed-{}", uuid::Uuid::new_v4()));
        let first = LedgerSigner::load_or_create(&dir).expect("create");
        let seed = std::fs::read(dir.join(LEDGER_SIGNING_SEED_FILE)).expect("seed file");
        assert_eq!(seed.len(), 32);
        let second = LedgerSigner::load_or_create(&dir).expect("reload");
        assert_eq!(first.public_key_pem(), second.public_key_pem());
        let _ = std::fs::remove_dir_all(&dir);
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

        // A failed insert must neither strand a new integration nor invalidate
        // the existing pairing code halfway through rotation.
        let expiry = "2099-01-02T00:00:00.000Z";
        assert!(store
            .create_external_mcp_integration(
                "mcp-2",
                "Other",
                "codex",
                &[],
                "all",
                &[],
                expiry,
                &sha256_hex("code-1"),
                expiry,
                60,
                4,
            )
            .is_err());
        assert!(store
            .get_external_mcp_integration_record("mcp-2")
            .unwrap()
            .is_none());
        store
            .conn
            .execute_batch(
                "CREATE TEMP TRIGGER reject_rotation BEFORE INSERT ON external_mcp_pairing_codes
             BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END;",
            )
            .unwrap();
        assert!(store
            .refresh_external_mcp_pairing_code("mcp-1", &sha256_hex("code-2"), expiry)
            .is_err());
        let original: String = store.conn.query_row(
            "SELECT pairing_hash FROM external_mcp_pairing_codes WHERE integration_id = 'mcp-1'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(original, sha256_hex("code-1"));
        store
            .conn
            .execute_batch("DROP TRIGGER reject_rotation")
            .unwrap();

        let refreshed = store
            .refresh_external_mcp_pairing_code(
                "mcp-1",
                &sha256_hex("code-2"),
                "2099-01-02T00:00:00.000Z",
            )
            .expect("refresh")
            .expect("some");
        assert_eq!(refreshed.integration_id, "mcp-1");

        assert!(
            store
                .revoke_external_mcp_integration("mcp-1")
                .expect("revoke")
        );
        assert!(
            !store
                .revoke_external_mcp_integration("mcp-1")
                .expect("revoke twice")
        );
        assert!(
            store
                .refresh_external_mcp_pairing_code(
                    "mcp-1",
                    &sha256_hex("code-3"),
                    "2099-01-02T00:00:00.000Z"
                )
                .expect("refresh after revoke")
                .is_none()
        );
    }
}
