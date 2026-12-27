//! SQLite repository for Project Agent / Group Coordinator state:
//! configs, linked projects, goals, tasks (+ dependencies), evidence,
//! documents (+ revisions/heads), activity log, thread index, digests,
//! managed workers, hub work items, and idempotency receipts.

#![allow(clippy::too_many_arguments)]

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use base64::Engine as _;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::repo::{now_iso, sha256_hex};
use crate::{SqliteStore, SqliteStoreError};

pub fn default_project_agent_limits_json() -> Value {
    json!({
        "maxConcurrentWorkers": 8,
        "maxNewWorkersPerTurn": 8,
        "maxWorkerCreationsPerGoal": 40,
        "maxAutomaticContinuationsPerGoal": 20,
        "maxRepairRoundsPerTask": 2,
    })
}

fn encode_cursor<T: Serialize>(value: &T) -> Option<String> {
    let raw = serde_json::to_vec(value).ok()?;
    Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw))
}

fn decode_cursor<T: for<'de> Deserialize<'de>>(cursor: &str) -> Option<T> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(cursor))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskCursor {
    created_at: String,
    id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivityCursor {
    sequence: Option<i64>,
    created_at: Option<String>,
    id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ProjectAgentConfigFullParams {
    pub project_id: String,
    pub coordinator_thread_id: String,
    pub coordinator_name: String,
    pub coordinator_model_selection_json: String,
    pub coordinator_provider_options_json: Option<String>,
    pub worker_routing_json: Option<String>,
    pub limits_json: String,
    pub capture_enabled: bool,
    pub enabled: bool,
    pub automation_id: Option<String>,
    pub goal: Option<String>,
    pub icon: Option<String>,
    pub coordinator_icon: Option<String>,
    pub coordinator_color: Option<String>,
    pub auto_memory_enabled: bool,
    pub library_path: Option<String>,
    pub library_remote_url: Option<String>,
    pub library_push_on_change: bool,
}

#[derive(Debug, Clone)]
pub struct ProjectAgentConfigRow {
    pub project_id: String,
    pub coordinator_thread_id: String,
    pub coordinator_name: String,
    pub coordinator_model_selection: Value,
    pub coordinator_provider_options: Option<Value>,
    pub worker_routing: Option<Value>,
    pub limits: Value,
    pub capture_enabled: bool,
    pub enabled: bool,
    pub automation_id: Option<String>,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
    pub disabled_at: Option<String>,
    pub goal: Option<String>,
    pub icon: Option<String>,
    pub coordinator_icon: Option<String>,
    pub coordinator_color: Option<String>,
    pub auto_memory_enabled: bool,
    pub library_path: Option<String>,
    pub library_remote_url: Option<String>,
    pub library_push_on_change: bool,
    pub paused_at: Option<String>,
    pub archived_at: Option<String>,
    pub paused_automation_ids: Option<Vec<String>>,
    pub linked_project_ids: Vec<String>,
}

/// A thread reached by a hub lifecycle action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectAgentGroupThread {
    pub thread_id: String,
    pub project_id: String,
    pub archived: bool,
    /// Its latest turn is running or its provider session is running or starting.
    pub live: bool,
}

/// Content of the seeded `instructions.md`; a head with this hash is not "configured".
pub const PROJECT_AGENT_SEED_INSTRUCTIONS: &str = "# Instructions\n\n";

/// Threads the first index pass marks as covered (`PROJECT_AGENT_INITIAL_SUMMARY_THREAD_COUNT`).
pub const PROJECT_AGENT_INITIAL_SUMMARY_THREAD_COUNT: usize = 20;

/// Digest summary stored when a hub is first configured (`INITIAL_PROJECT_DIGEST_SUMMARY`).
pub const INITIAL_PROJECT_DIGEST_SUMMARY: &str = "Coordinator is ready.";

/// Live inputs for the coordinator status, read from the coordinator thread projection.
#[derive(Debug, Clone, Default)]
pub struct CoordinatorThreadState {
    pub archived: bool,
    pub pending_requests: bool,
    pub session_status: Option<String>,
}

/// Mirrors `resolveGroupCoordinatorStatus` in `packages/shared/src/groupThreadState.ts`:
/// the goal lifecycle wins, then the coordinator thread's live session decides
/// between "running" and "idle". Hub pause/archive state lives on the config
/// (`pausedAt`/`archivedAt`), not in this status.
pub fn resolve_coordinator_status(
    goal_status: Option<&str>,
    thread: Option<&CoordinatorThreadState>,
) -> &'static str {
    match goal_status {
        Some("paused") => return "paused",
        Some("stopped" | "cancelled") => return "stopped",
        Some("active") => return "running",
        _ => {}
    }
    let Some(thread) = thread.filter(|t| !t.archived) else {
        return "idle";
    };
    let session = thread.session_status.as_deref();
    let can_answer = !matches!(session, Some("closed" | "error" | "stopped"));
    if (can_answer && thread.pending_requests)
        || matches!(session, Some("running" | "starting" | "connecting"))
    {
        return "running";
    }
    "idle"
}

impl ProjectAgentConfigRow {
    pub fn to_contract_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("projectId".into(), json!(self.project_id));
        obj.insert(
            "coordinatorThreadId".into(),
            json!(self.coordinator_thread_id),
        );
        obj.insert("coordinatorName".into(), json!(self.coordinator_name));
        obj.insert(
            "coordinatorModelSelection".into(),
            self.coordinator_model_selection.clone(),
        );
        if let Some(opts) = &self.coordinator_provider_options {
            if opts.is_object() {
                obj.insert("coordinatorProviderOptions".into(), opts.clone());
            }
        }
        if let Some(wr) = &self.worker_routing {
            if wr.is_object() {
                obj.insert("workerRouting".into(), wr.clone());
            }
        }
        obj.insert("limits".into(), self.limits.clone());
        obj.insert("captureEnabled".into(), json!(self.capture_enabled));
        obj.insert("enabled".into(), json!(self.enabled));
        obj.insert("automationId".into(), json!(self.automation_id));
        obj.insert("revision".into(), json!(self.revision.max(0)));
        obj.insert("createdAt".into(), json!(self.created_at));
        obj.insert("updatedAt".into(), json!(self.updated_at));
        obj.insert("disabledAt".into(), json!(self.disabled_at));
        if let Some(goal) = &self.goal {
            obj.insert("goal".into(), json!(goal));
        }
        if let Some(icon) = self.icon.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("icon".into(), json!(icon));
        }
        if let Some(icon) = self
            .coordinator_icon
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("coordinatorIcon".into(), json!(icon));
        }
        if let Some(color) = self
            .coordinator_color
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("coordinatorColor".into(), json!(color));
        }
        obj.insert("autoMemoryEnabled".into(), json!(self.auto_memory_enabled));
        obj.insert("linkedProjectIds".into(), json!(self.linked_project_ids));
        if let Some(lp) = self
            .library_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("libraryPath".into(), json!(lp));
        }
        if let Some(url) = self
            .library_remote_url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("libraryRemoteUrl".into(), json!(url));
        }
        obj.insert(
            "libraryPushOnChange".into(),
            json!(self.library_push_on_change),
        );
        obj.insert("pausedAt".into(), json!(self.paused_at));
        obj.insert("archivedAt".into(), json!(self.archived_at));
        // The TypeScript server always carried the list (`existing ?? []`).
        obj.insert(
            "pausedAutomationIds".into(),
            json!(self.paused_automation_ids.clone().unwrap_or_default()),
        );
        Value::Object(obj)
    }
}

const CONFIG_SELECT: &str = "SELECT
    project_id, coordinator_thread_id, coordinator_name, coordinator_model_selection_json,
    coordinator_provider_options_json, worker_routing_json, limits_json, capture_enabled,
    enabled, automation_id, revision, created_at, updated_at, disabled_at,
    goal, icon, auto_memory_enabled, library_path, library_remote_url, library_push_on_change,
    coordinator_icon, coordinator_color, paused_at, archived_at, paused_automation_ids
 FROM project_agent_configs";

fn normalize_limits(raw: &str) -> Value {
    let parsed = serde_json::from_str::<Value>(raw).unwrap_or_else(|_| json!({}));
    let defaults = default_project_agent_limits_json();
    let pick = |key: &str| {
        parsed
            .get(key)
            .and_then(Value::as_i64)
            .filter(|v| *v >= 1)
            .unwrap_or_else(|| defaults[key].as_i64().unwrap_or(1))
    };
    let mut limits = json!({
        "maxConcurrentWorkers": pick("maxConcurrentWorkers"),
        "maxNewWorkersPerTurn": pick("maxNewWorkersPerTurn"),
        "maxWorkerCreationsPerGoal": pick("maxWorkerCreationsPerGoal"),
        "maxAutomaticContinuationsPerGoal": pick("maxAutomaticContinuationsPerGoal"),
        "maxRepairRoundsPerTask": pick("maxRepairRoundsPerTask"),
    });
    // Absent means the Hub never waits for quota.
    if let Some(percent) = parsed["pauseAtUsagePercent"]
        .as_i64()
        .filter(|percent| (1..=100).contains(percent))
    {
        limits["pauseAtUsagePercent"] = json!(percent);
    }
    limits
}

fn decode_config_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectAgentConfigRow> {
    let model_raw: String = r.get(3)?;
    let opts_raw: Option<String> = r.get(4)?;
    let routing_raw: Option<String> = r.get(5)?;
    let limits_raw: String = r.get(6)?;
    let paused_auto_raw: Option<String> = r.get(24)?;
    Ok(ProjectAgentConfigRow {
        project_id: r.get(0)?,
        coordinator_thread_id: r.get(1)?,
        coordinator_name: r.get(2)?,
        coordinator_model_selection: serde_json::from_str(&model_raw)
            .unwrap_or_else(|_| json!({ "provider": "codex", "model": "gpt-5.4" })),
        coordinator_provider_options: opts_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok()),
        worker_routing: routing_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok()),
        limits: normalize_limits(&limits_raw),
        capture_enabled: r.get::<_, i64>(7)? != 0,
        enabled: r.get::<_, i64>(8)? != 0,
        automation_id: r.get(9)?,
        revision: r.get(10)?,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
        disabled_at: r.get(13)?,
        goal: r.get(14)?,
        icon: r.get(15)?,
        auto_memory_enabled: r.get::<_, i64>(16)? != 0,
        library_path: r.get(17)?,
        library_remote_url: r.get(18)?,
        library_push_on_change: r.get::<_, i64>(19)? != 0,
        coordinator_icon: r.get(20)?,
        coordinator_color: r.get(21)?,
        paused_at: r.get(22)?,
        archived_at: r.get(23)?,
        paused_automation_ids: paused_auto_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok()),
        linked_project_ids: Vec::new(),
    })
}

fn decode_goal_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let limits_raw: String = r.get(6)?;
    Ok(json!({
        "id": r.get::<_, String>(0)?,
        "projectId": r.get::<_, String>(1)?,
        "objective": r.get::<_, String>(2)?,
        "authorizationSource": r.get::<_, String>(3)?,
        "scopeVersion": r.get::<_, i64>(4)?.max(1),
        "acceptanceCriteria": r.get::<_, Option<String>>(5)?,
        "limits": normalize_limits(&limits_raw),
        "status": r.get::<_, String>(7)?,
        "continuationCount": r.get::<_, i64>(8)?.max(0),
        "workerCreationCount": r.get::<_, i64>(9)?.max(0),
        "authorizedAt": r.get::<_, String>(10)?,
        "revision": r.get::<_, i64>(11)?.max(0),
        "createdAt": r.get::<_, String>(12)?,
        "updatedAt": r.get::<_, String>(13)?,
    }))
}

impl SqliteStore {
    // -----------------------------------------------------------------------
    // Receipts (idempotency)
    // -----------------------------------------------------------------------

    pub fn get_project_agent_receipt(
        &self,
        request_id: &str,
    ) -> Result<Option<(String, Value)>, SqliteStoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT operation, result_json FROM project_agent_receipts WHERE request_id = ?1",
                params![request_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        Ok(row.map(|(op, raw)| {
            (
                op,
                serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null),
            )
        }))
    }

    pub fn put_project_agent_receipt(
        &self,
        request_id: &str,
        project_id: &str,
        operation: &str,
        result: &Value,
    ) -> Result<(), SqliteStoreError> {
        let now = now_iso();
        let raw = serde_json::to_string(result).unwrap_or_else(|_| "null".to_string());
        self.conn.execute(
            "INSERT INTO project_agent_receipts (request_id, project_id, operation, result_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(request_id) DO NOTHING",
            params![request_id, project_id, operation, raw, now],
        )?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Linked projects
    // -----------------------------------------------------------------------

    pub fn list_project_agent_linked_projects(
        &self,
        project_id: &str,
    ) -> Result<Vec<String>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT linked_project_id FROM project_agent_linked_projects
             WHERE project_id = ?1 ORDER BY created_at ASC, linked_project_id ASC",
        )?;
        let rows = stmt
            .query_map(params![project_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn link_project_agent_project(
        &self,
        project_id: &str,
        linked_project_id: &str,
    ) -> Result<bool, SqliteStoreError> {
        let now = now_iso();
        let changed = self.conn.execute(
            "INSERT OR IGNORE INTO project_agent_linked_projects (project_id, linked_project_id, created_at)
             VALUES (?1, ?2, ?3)",
            params![project_id, linked_project_id, now],
        )?;
        Ok(changed > 0)
    }

    pub fn update_project_agent_link(
        &self,
        project_id: &str,
        linked_project_id: &str,
        link: bool,
        title: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        self.update_project_agent_link_as(project_id, linked_project_id, link, title, "user", None)
    }

    /// [`Self::update_project_agent_link`] recorded as `actor_kind` (TypeScript
    /// `linkProjectIntoGroup`: the coordinator links repositories too).
    pub fn update_project_agent_link_as(
        &self,
        project_id: &str,
        linked_project_id: &str,
        link: bool,
        title: &str,
        actor_kind: &str,
        actor_thread_id: Option<&str>,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let changed = if link {
            self.link_project_agent_project(project_id, linked_project_id)?
        } else {
            self.unlink_project_agent_project(project_id, linked_project_id)?
        };
        let activity = if changed {
            let verb = if link { "Linked" } else { "Unlinked" };
            Some(self.append_project_agent_activity(
                project_id,
                "config-updated",
                actor_kind,
                actor_thread_id,
                None,
                None,
                None,
                &format!("{verb} repository {title}"),
            )?)
        } else {
            None
        };
        tx.commit()?;
        Ok(activity)
    }
    pub fn unlink_project_agent_project(
        &self,
        project_id: &str,
        linked_project_id: &str,
    ) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "DELETE FROM project_agent_linked_projects WHERE project_id = ?1 AND linked_project_id = ?2",
            params![project_id, linked_project_id],
        )?;
        Ok(changed > 0)
    }

    // -----------------------------------------------------------------------
    // Configs & lifecycle
    // -----------------------------------------------------------------------

    pub fn get_project_agent_config_row(
        &self,
        project_id: &str,
    ) -> Result<Option<ProjectAgentConfigRow>, SqliteStoreError> {
        let sql = format!("{CONFIG_SELECT} WHERE project_id = ?1");
        let Some(mut row) = self
            .conn
            .query_row(&sql, params![project_id], decode_config_row)
            .optional()?
        else {
            return Ok(None);
        };
        row.linked_project_ids = self.list_project_agent_linked_projects(project_id)?;
        Ok(Some(row))
    }

    pub fn upsert_project_agent_config_full(
        &self,
        p: &ProjectAgentConfigFullParams,
        expected_revision: Option<i64>,
    ) -> Result<Result<ProjectAgentConfigRow, String>, SqliteStoreError> {
        let existing = self.get_project_agent_config_row(&p.project_id)?;
        if let Some(exp) = expected_revision {
            let current_rev = existing.as_ref().map(|c| c.revision).unwrap_or(0);
            if current_rev != exp {
                return Ok(Err(format!(
                    "Project agent revision mismatch: expected {exp}, current is {current_rev}."
                )));
            }
        }
        let now = now_iso();
        let next_rev = existing.as_ref().map(|c| c.revision + 1).unwrap_or(1);
        let coordinator_thread_id = existing
            .as_ref()
            .map(|c| c.coordinator_thread_id.as_str())
            .unwrap_or(&p.coordinator_thread_id);
        self.conn.execute(
            "INSERT INTO project_agent_configs (
               project_id, coordinator_thread_id, coordinator_name, coordinator_model_selection_json,
               coordinator_provider_options_json, worker_routing_json, limits_json,
               capture_enabled, enabled, automation_id, revision, created_at, updated_at, disabled_at,
               goal, icon, auto_memory_enabled, library_path, library_remote_url, library_push_on_change,
               coordinator_icon, coordinator_color, paused_at, archived_at, paused_automation_ids
             ) VALUES (
               ?1, ?2, ?3, ?4,
               ?5, ?6, ?7,
               ?8, ?9, ?10, ?11, ?12, ?12, NULL,
               ?13, ?14, ?15, ?16, ?17, ?18,
               ?19, ?20, NULL, NULL, NULL
             )
             ON CONFLICT(project_id) DO UPDATE SET
               coordinator_name = excluded.coordinator_name,
               coordinator_model_selection_json = excluded.coordinator_model_selection_json,
               coordinator_provider_options_json = excluded.coordinator_provider_options_json,
               worker_routing_json = excluded.worker_routing_json,
               limits_json = excluded.limits_json,
               capture_enabled = excluded.capture_enabled,
               enabled = excluded.enabled,
               automation_id = COALESCE(excluded.automation_id, project_agent_configs.automation_id),
               revision = excluded.revision,
               updated_at = excluded.updated_at,
               goal = excluded.goal,
               icon = excluded.icon,
               auto_memory_enabled = excluded.auto_memory_enabled,
               library_path = excluded.library_path,
               library_remote_url = excluded.library_remote_url,
               library_push_on_change = excluded.library_push_on_change,
               coordinator_icon = excluded.coordinator_icon,
               coordinator_color = excluded.coordinator_color",
            params![
                p.project_id,
                coordinator_thread_id,
                p.coordinator_name,
                p.coordinator_model_selection_json,
                p.coordinator_provider_options_json,
                p.worker_routing_json,
                p.limits_json,
                i64::from(p.capture_enabled),
                i64::from(p.enabled),
                p.automation_id,
                next_rev,
                now,
                p.goal,
                p.icon,
                i64::from(p.auto_memory_enabled),
                p.library_path,
                p.library_remote_url,
                i64::from(p.library_push_on_change),
                p.coordinator_icon,
                p.coordinator_color,
            ],
        )?;
        let row = self
            .get_project_agent_config_row(&p.project_id)?
            .ok_or_else(|| SqliteStoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))?;
        Ok(Ok(row))
    }

    /// Enabled, live automations of a project: what a hub pause or archive turns off
    /// (TypeScript `disableGroupAutomations`).
    pub fn list_enabled_project_automation_ids(
        &self,
        project_id: &str,
    ) -> Result<Vec<String>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT automation_id FROM automation_definitions
             WHERE project_id = ?1 AND enabled = 1 AND archived_at IS NULL
             ORDER BY automation_id",
        )?;
        let ids = stmt
            .query_map(params![project_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    /// Saves a hub lifecycle change: the pause and archive stamps and the automations the
    /// lifecycle turned off, so resume/unarchive restore only those.
    pub fn save_project_agent_lifecycle(
        &self,
        project_id: &str,
        paused_at: Option<&str>,
        archived_at: Option<&str>,
        paused_automation_ids: &[String],
    ) -> Result<Option<ProjectAgentConfigRow>, SqliteStoreError> {
        let Some(current) = self.get_project_agent_config_row(project_id)? else {
            return Ok(None);
        };
        let ids_json =
            serde_json::to_string(paused_automation_ids).unwrap_or_else(|_| "[]".to_string());
        self.conn.execute(
            "UPDATE project_agent_configs
             SET paused_at = ?1, archived_at = ?2, paused_automation_ids = ?3, revision = ?4,
                 updated_at = ?5
             WHERE project_id = ?6",
            params![
                paused_at,
                archived_at,
                ids_json,
                current.revision + 1,
                now_iso(),
                project_id
            ],
        )?;
        self.get_project_agent_config_row(project_id)
    }

    /// The threads a hub lifecycle action reaches (TypeScript `listGroupThreadShells`): the
    /// hub's own threads, its indexed threads, task assignees and managed workers, without the
    /// coordinator. Threads that no longer exist are left out.
    pub fn list_project_agent_group_threads(
        &self,
        project_id: &str,
        coordinator_thread_id: Option<&str>,
    ) -> Result<Vec<ProjectAgentGroupThread>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "WITH ids(thread_id) AS (
                 SELECT thread_id FROM projection_threads
                  WHERE project_id = ?1 AND deleted_at IS NULL
                 UNION SELECT thread_id FROM project_agent_thread_index WHERE project_id = ?1
                 UNION SELECT assigned_thread_id FROM project_agent_tasks
                  WHERE project_id = ?1 AND assigned_thread_id IS NOT NULL
                 UNION SELECT thread_id FROM project_agent_managed_workers WHERE project_id = ?1
             )
             SELECT t.thread_id, t.project_id, t.archived_at IS NOT NULL,
                    EXISTS (SELECT 1 FROM projection_turns pt
                             WHERE pt.thread_id = t.thread_id AND pt.turn_id = t.latest_turn_id
                               AND pt.state = 'running')
                    OR EXISTS (SELECT 1 FROM projection_thread_sessions s
                                WHERE s.thread_id = t.thread_id
                                  AND s.status IN ('running', 'starting'))
             FROM ids JOIN projection_threads t ON t.thread_id = ids.thread_id
             WHERE t.deleted_at IS NULL AND (?2 IS NULL OR t.thread_id <> ?2)
             ORDER BY t.thread_id",
        )?;
        let rows = stmt
            .query_map(params![project_id, coordinator_thread_id], |r| {
                Ok(ProjectAgentGroupThread {
                    thread_id: r.get(0)?,
                    project_id: r.get(1)?,
                    archived: r.get(2)?,
                    live: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Whether the thread's latest turn is still running.
    pub fn thread_latest_turn_running(&self, thread_id: &str) -> Result<bool, SqliteStoreError> {
        let running = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM projection_threads t
                             JOIN projection_turns pt
                               ON pt.thread_id = t.thread_id AND pt.turn_id = t.latest_turn_id
                             WHERE t.thread_id = ?1 AND pt.state = 'running')",
            params![thread_id],
            |r| r.get::<_, bool>(0),
        )?;
        Ok(running)
    }

    pub fn purge_project_agent_rows(&self, project_id: &str) -> Result<(), SqliteStoreError> {
        const TABLES: &[&str] = &[
            "project_agent_task_attempts",
            "project_agent_task_dependencies",
            "project_agent_evidence",
            "project_agent_tasks",
            "project_agent_goals",
            "project_agent_documents",
            "project_agent_document_heads",
            "project_agent_activity",
            "project_agent_digests",
            "project_agent_event_inbox",
            "project_agent_managed_workers",
            "project_agent_work_items",
            "project_agent_work_requests",
            "project_agent_cursors",
            "project_agent_thread_index",
            "project_agent_linked_projects",
            "project_agent_receipts",
            "project_agent_configs",
        ];
        for table in TABLES {
            let sql = format!("DELETE FROM {table} WHERE project_id = ?1");
            self.conn.execute(&sql, params![project_id])?;
        }
        Ok(())
    }

    pub fn list_project_agent_summaries_full(&self) -> Result<Vec<Value>, SqliteStoreError> {
        let sql = format!("{CONFIG_SELECT} ORDER BY created_at DESC");
        let mut stmt = self.conn.prepare(&sql)?;
        let configs = stmt
            .query_map([], decode_config_row)?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(configs.len());
        for mut cfg in configs {
            cfg.linked_project_ids = self.list_project_agent_linked_projects(&cfg.project_id)?;
            let mut member_threads = BTreeSet::new();
            member_threads.insert(cfg.coordinator_thread_id.clone());
            for entry in self.list_project_agent_thread_index(&cfg.project_id)? {
                if let Some(tid) = entry["threadId"].as_str() {
                    if !entry["excluded"].as_bool().unwrap_or(false) {
                        member_threads.insert(tid.to_string());
                    }
                }
            }
            {
                let mut t_stmt = self.conn.prepare(
                    "SELECT assigned_thread_id FROM project_agent_tasks
                     WHERE project_id = ?1 AND assigned_thread_id IS NOT NULL",
                )?;
                let assigned = t_stmt
                    .query_map(params![cfg.project_id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                for tid in assigned {
                    member_threads.insert(tid);
                }
            }
            let mut needs_you_stmt = self.conn.prepare(
                "SELECT thread_id FROM project_agent_managed_workers
                 WHERE project_id = ?1 AND needs_you != 0",
            )?;
            let needs_you: Vec<String> = needs_you_stmt
                .query_map(params![cfg.project_id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;

            let has_open_goal: bool = self
                .conn
                .query_row(
                    "SELECT 1 FROM project_agent_goals
                     WHERE project_id = ?1 AND status IN ('active', 'paused') LIMIT 1",
                    params![cfg.project_id],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            // Customized means the head differs from the seeded body, not merely rev > 1:
            // imported instructions land at revision 1.
            let seed_instructions_hash = sha256_hex(PROJECT_AGENT_SEED_INSTRUCTIONS);
            let instructions_configured: bool = self
                .conn
                .query_row(
                    "SELECT content_hash FROM project_agent_document_heads
                     WHERE project_id = ?1 AND logical_path = 'instructions.md'",
                    params![cfg.project_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .is_some_and(|hash| hash != seed_instructions_hash);
            let has_goal =
                has_open_goal || cfg.goal.as_deref().is_some_and(|g| !g.trim().is_empty());
            let coordinator_status = self.project_agent_coordinator_status(&cfg)?;

            out.push(json!({
                "projectId": cfg.project_id,
                "configured": true,
                "coordinatorName": cfg.coordinator_name,
                "coordinatorThreadId": cfg.coordinator_thread_id,
                "coordinatorIcon": cfg.coordinator_icon,
                "coordinatorColor": cfg.coordinator_color,
                "coordinatorStatus": coordinator_status,
                "pausedAt": cfg.paused_at,
                "archivedAt": cfg.archived_at,
                "revision": cfg.revision.max(0),
                "memberThreadIds": member_threads.into_iter().collect::<Vec<_>>(),
                "needsYouThreadIds": needs_you,
                "linkedProjectIds": cfg.linked_project_ids,
                "hasGoal": has_goal,
                "instructionsConfigured": instructions_configured,
            }));
        }
        Ok(out)
    }

    /// Coordinator status for an overview or summary row: goal lifecycle first,
    /// then the coordinator thread's live session (see [`resolve_coordinator_status`]).
    pub fn project_agent_coordinator_status(
        &self,
        cfg: &ProjectAgentConfigRow,
    ) -> Result<&'static str, SqliteStoreError> {
        let goal_status: Option<String> = self
            .conn
            .query_row(
                "SELECT status FROM project_agent_goals
                 WHERE project_id = ?1 AND status IN ('active', 'paused')
                 ORDER BY updated_at DESC, goal_id DESC LIMIT 1",
                params![cfg.project_id],
                |r| r.get(0),
            )
            .optional()?;
        let thread: Option<CoordinatorThreadState> = self
            .conn
            .query_row(
                "SELECT t.archived_at IS NOT NULL,
                        t.pending_approval_count + t.pending_user_input_count > 0,
                        s.status
                 FROM projection_threads t
                 LEFT JOIN projection_thread_sessions s ON s.thread_id = t.thread_id
                 WHERE t.thread_id = ?1 AND t.deleted_at IS NULL",
                params![cfg.coordinator_thread_id],
                |r| {
                    Ok(CoordinatorThreadState {
                        archived: r.get(0)?,
                        pending_requests: r.get(1)?,
                        session_status: r.get(2)?,
                    })
                },
            )
            .optional()?;
        Ok(resolve_coordinator_status(
            goal_status.as_deref(),
            thread.as_ref(),
        ))
    }

    /// Marks this hub's threads in the summary index, as `indexProjectThreads` did:
    /// the newest [`PROJECT_AGENT_INITIAL_SUMMARY_THREAD_COUNT`] non-excluded threads
    /// count as covered; the rest stay pending. Returns the upserted entries and the
    /// resulting `(summarized, pending)` counts.
    pub fn index_project_agent_threads(
        &self,
        project_id: &str,
    ) -> Result<(Vec<Value>, i64, i64), SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id, archived_at, updated_at
             FROM projection_threads
             WHERE project_id = ?1 AND deleted_at IS NULL
             ORDER BY updated_at DESC, thread_id ASC",
        )?;
        let threads = stmt
            .query_map(params![project_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let existing = self.list_project_agent_thread_index(project_id)?;
        let by_id: HashMap<String, &Value> = existing
            .iter()
            .filter_map(|e| e["threadId"].as_str().map(|id| (id.to_string(), e)))
            .collect();
        let mut assigned = existing
            .iter()
            .filter(|e| {
                e["summaryStatus"].as_str() == Some("covered")
                    && !e["excluded"].as_bool().unwrap_or(false)
            })
            .count();
        let now = now_iso();
        let mut upserted = Vec::new();
        for (thread_id, archived_at, updated_at) in threads {
            let prior = by_id.get(&thread_id).copied();
            let excluded = prior.is_some_and(|p| p["excluded"].as_bool().unwrap_or(false));
            let already_covered =
                !excluded && prior.is_some_and(|p| p["summaryStatus"].as_str() == Some("covered"));
            let covered = already_covered
                || (!excluded && assigned < PROJECT_AGENT_INITIAL_SUMMARY_THREAD_COUNT);
            if covered && !already_covered {
                assigned += 1;
            }
            let status = if excluded {
                "skipped"
            } else if covered {
                "covered"
            } else {
                "pending"
            };
            let prior_summarized = prior.and_then(|p| p["lastSummarizedAt"].as_str());
            let last_summarized = if covered {
                Some(prior_summarized.unwrap_or(now.as_str()))
            } else {
                prior_summarized
            };
            let unchanged = prior.is_some_and(|p| {
                p["excluded"].as_bool() == Some(excluded)
                    && p["archived"].as_bool() == Some(archived_at.is_some())
                    && p["summaryStatus"].as_str() == Some(status)
                    && p["lastUpdatedAt"].as_str() == Some(updated_at.as_str())
                    && p["lastSummarizedAt"].as_str() == last_summarized
            });
            if unchanged {
                continue;
            }
            upserted.push(self.upsert_project_agent_thread_index(
                project_id,
                &thread_id,
                excluded,
                archived_at.is_some(),
                status,
                Some(&updated_at),
                last_summarized,
            )?);
        }
        let index = self.list_project_agent_thread_index(project_id)?;
        let summarized = index
            .iter()
            .filter(|e| e["summaryStatus"].as_str() == Some("covered"))
            .count() as i64;
        let pending = index
            .iter()
            .filter(|e| {
                !e["excluded"].as_bool().unwrap_or(false)
                    && e["summaryStatus"].as_str() == Some("pending")
            })
            .count() as i64;
        Ok((upserted, summarized, pending))
    }

    /// Stores the first digest of a newly configured hub (the TypeScript
    /// server's `saveDigest` call in `configure`).
    pub fn save_initial_project_agent_digest(
        &self,
        project_id: &str,
        summarized_thread_count: i64,
        pending_thread_count: i64,
    ) -> Result<Value, SqliteStoreError> {
        let now = now_iso();
        let historical_coverage = if pending_thread_count > 0 {
            "partial"
        } else {
            "none"
        };
        self.conn.execute(
            "INSERT INTO project_agent_digests (
               project_id, summary, focus_items_json, coverage_from_sequence, coverage_to_sequence,
               historical_coverage, summarized_thread_count, pending_thread_count, generation_state,
               generated_at, last_good_at, last_error, pinned_focus_json
             ) VALUES (?1, ?2, '[]', 0, 0, ?3, ?4, ?5, 'idle', ?6, ?6, NULL, '[]')
             ON CONFLICT(project_id) DO UPDATE SET
               summary = excluded.summary,
               focus_items_json = excluded.focus_items_json,
               coverage_from_sequence = 0,
               coverage_to_sequence = 0,
               historical_coverage = excluded.historical_coverage,
               summarized_thread_count = excluded.summarized_thread_count,
               pending_thread_count = excluded.pending_thread_count,
               generation_state = 'idle',
               generated_at = excluded.generated_at,
               last_good_at = excluded.last_good_at,
               last_error = NULL",
            params![
                project_id,
                INITIAL_PROJECT_DIGEST_SUMMARY,
                historical_coverage,
                summarized_thread_count.max(0),
                pending_thread_count.max(0),
                now,
            ],
        )?;
        self.get_project_agent_digest(project_id)?
            .ok_or_else(|| SqliteStoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))
    }

    /// Links the hub's project-event heartbeat automation, bumping the revision
    /// under an optimistic check (the second `saveConfig` in TS `configure`).
    pub fn set_project_agent_automation_id(
        &self,
        project_id: &str,
        automation_id: &str,
        expected_revision: i64,
    ) -> Result<Result<ProjectAgentConfigRow, String>, SqliteStoreError> {
        let now = now_iso();
        let changed = self.conn.execute(
            "UPDATE project_agent_configs
             SET automation_id = ?1, revision = revision + 1, updated_at = ?2
             WHERE project_id = ?3 AND revision = ?4",
            params![automation_id, now, project_id, expected_revision],
        )?;
        if changed == 0 {
            return Ok(Err(
                "Coordinator settings changed. Reload and retry.".to_string()
            ));
        }
        self.get_project_agent_config_row(project_id)?
            .map(Ok)
            .ok_or_else(|| SqliteStoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))
    }

    // -----------------------------------------------------------------------
    // Goals
    // -----------------------------------------------------------------------

    pub fn get_active_project_agent_goal(
        &self,
        project_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT goal_id, project_id, objective, authorization_source, scope_version,
                        acceptance_criteria, limits_json, status, continuation_count,
                        worker_creation_count, authorized_at, revision, created_at, updated_at
                 FROM project_agent_goals
                 WHERE project_id = ?1 AND status IN ('active', 'paused')
                 ORDER BY updated_at DESC, goal_id DESC LIMIT 1",
                params![project_id],
                decode_goal_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn get_project_agent_goal(
        &self,
        project_id: &str,
        goal_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT goal_id, project_id, objective, authorization_source, scope_version,
                        acceptance_criteria, limits_json, status, continuation_count,
                        worker_creation_count, authorized_at, revision, created_at, updated_at
                 FROM project_agent_goals
                 WHERE project_id = ?1 AND goal_id = ?2",
                params![project_id, goal_id],
                decode_goal_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn create_project_agent_goal(
        &self,
        project_id: &str,
        objective: &str,
        acceptance_criteria: Option<&str>,
        limits_json: &str,
    ) -> Result<Result<Value, String>, SqliteStoreError> {
        if self.get_active_project_agent_goal(project_id)?.is_some() {
            return Ok(Err(
                "Project already has an active or paused goal. Stop it before starting a new one."
                    .to_string(),
            ));
        }
        let goal_id = Uuid::new_v4().to_string();
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO project_agent_goals (
               goal_id, project_id, objective, authorization_source, scope_version,
               acceptance_criteria, limits_json, status, continuation_count,
               worker_creation_count, authorized_at, revision, created_at, updated_at
             ) VALUES (
               ?1, ?2, ?3, 'user', 1,
               ?4, ?5, 'active', 0,
               0, ?6, 1, ?6, ?6
             )",
            params![
                goal_id,
                project_id,
                objective,
                acceptance_criteria,
                limits_json,
                now
            ],
        )?;
        let goal = self
            .get_project_agent_goal(project_id, &goal_id)?
            .ok_or_else(|| SqliteStoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))?;
        Ok(Ok(goal))
    }

    pub fn update_project_agent_goal(
        &self,
        project_id: &str,
        goal_id: &str,
        expected_revision: i64,
        objective: Option<&str>,
        acceptance_criteria: Option<Option<&str>>,
        scope_version: Option<i64>,
        status: Option<&str>,
    ) -> Result<Result<Value, String>, SqliteStoreError> {
        let Some(current) = self.get_project_agent_goal(project_id, goal_id)? else {
            return Ok(Err("Project goal was not found.".to_string()));
        };
        let current_rev = current["revision"].as_i64().unwrap_or(0);
        if current_rev != expected_revision {
            return Ok(Err(format!(
                "Project goal revision mismatch: expected {expected_revision}, current is {current_rev}."
            )));
        }
        let now = now_iso();
        let next_rev = current_rev + 1;
        let next_objective =
            objective.unwrap_or_else(|| current["objective"].as_str().unwrap_or_default());
        let next_ac = match acceptance_criteria {
            Some(v) => v.map(ToString::to_string),
            None => current["acceptanceCriteria"]
                .as_str()
                .map(ToString::to_string),
        };
        let next_scope = scope_version
            .unwrap_or_else(|| current["scopeVersion"].as_i64().unwrap_or(1))
            .max(1);
        let next_status = status.unwrap_or_else(|| current["status"].as_str().unwrap_or("active"));
        self.conn.execute(
            "UPDATE project_agent_goals
             SET objective = ?1, acceptance_criteria = ?2, scope_version = ?3,
                 status = ?4, revision = ?5, updated_at = ?6
             WHERE project_id = ?7 AND goal_id = ?8 AND revision = ?9",
            params![
                next_objective,
                next_ac,
                next_scope,
                next_status,
                next_rev,
                now,
                project_id,
                goal_id,
                expected_revision,
            ],
        )?;
        let updated = self
            .get_project_agent_goal(project_id, goal_id)?
            .ok_or_else(|| SqliteStoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))?;
        Ok(Ok(updated))
    }

    // -----------------------------------------------------------------------
    // Tasks (+ dependencies & cycle guard)
    // -----------------------------------------------------------------------

    fn load_task_dependencies(&self, task_id: &str) -> Result<Vec<String>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT depends_on_task_id FROM project_agent_task_dependencies
             WHERE task_id = ?1 ORDER BY depends_on_task_id ASC",
        )?;
        let rows = stmt
            .query_map(params![task_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn has_dependency_cycle(
        &self,
        project_id: &str,
        task_id: &str,
        proposed_deps: &[String],
    ) -> Result<bool, SqliteStoreError> {
        if proposed_deps.iter().any(|d| d == task_id) {
            return Ok(true);
        }
        let mut stmt = self.conn.prepare(
            "SELECT task_id, depends_on_task_id FROM project_agent_task_dependencies WHERE project_id = ?1",
        )?;
        let mut graph: HashMap<String, Vec<String>> = HashMap::new();
        let rows = stmt.query_map(params![project_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (from, to) = row?;
            if from != task_id {
                graph.entry(from).or_default().push(to);
            }
        }
        graph.insert(task_id.to_string(), proposed_deps.to_vec());

        // Check whether `task_id` is reachable from any of its proposed dependencies.
        let mut visited: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<String> = proposed_deps.iter().cloned().collect();
        while let Some(node) = queue.pop_front() {
            if node == task_id {
                return Ok(true);
            }
            if !visited.insert(node.clone()) {
                continue;
            }
            if let Some(nexts) = graph.get(&node) {
                for n in nexts {
                    queue.push_back(n.clone());
                }
            }
        }
        Ok(false)
    }

    pub fn get_project_agent_task(
        &self,
        project_id: &str,
        task_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT task_id, project_id, goal_id, title, description, acceptance_criteria,
                        status, assigned_thread_id, repair_count, archived_at, revision,
                        created_at, updated_at
                 FROM project_agent_tasks
                 WHERE project_id = ?1 AND task_id = ?2",
                params![project_id, task_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, i64>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, i64>(10)?,
                        r.get::<_, String>(11)?,
                        r.get::<_, String>(12)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            id,
            pid,
            gid,
            title,
            description,
            acceptance_criteria,
            status,
            assigned_thread_id,
            repair_count,
            archived_at,
            revision,
            created_at,
            updated_at,
        )) = row
        else {
            return Ok(None);
        };
        let deps = self.load_task_dependencies(&id)?;
        Ok(Some(json!({
            "id": id,
            "projectId": pid,
            "goalId": gid,
            "title": title,
            "description": description,
            "acceptanceCriteria": acceptance_criteria,
            "status": status,
            "dependsOnTaskIds": deps,
            "assignedThreadId": assigned_thread_id,
            "repairCount": repair_count.max(0),
            "archivedAt": archived_at,
            "revision": revision.max(0),
            "createdAt": created_at,
            "updatedAt": updated_at,
        })))
    }

    pub fn list_project_agent_tasks(
        &self,
        project_id: &str,
        goal_id: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
        include_archived: bool,
    ) -> Result<(Vec<Value>, Option<String>), SqliteStoreError> {
        let clamped_limit = limit.clamp(1, 100);
        let parsed_cursor = cursor.and_then(decode_cursor::<TaskCursor>);
        let cursor_created_at = parsed_cursor.as_ref().map(|c| c.created_at.clone());
        let cursor_id = parsed_cursor.as_ref().map(|c| c.id.clone());
        let fetch_limit = i64::try_from(clamped_limit + 1).unwrap_or(101);

        let mut stmt = self.conn.prepare(
            "SELECT task_id, project_id, goal_id, title, description, acceptance_criteria,
                    status, assigned_thread_id, repair_count, archived_at, revision,
                    created_at, updated_at
             FROM project_agent_tasks
             WHERE project_id = ?1
               AND (?2 IS NULL OR goal_id = ?2)
               AND (?3 != 0 OR archived_at IS NULL)
               AND (
                 ?4 IS NULL
                 OR created_at < ?4
                 OR (created_at = ?4 AND task_id < ?5)
               )
             ORDER BY created_at DESC, task_id DESC
             LIMIT ?6",
        )?;
        let rows = stmt
            .query_map(
                params![
                    project_id,
                    goal_id,
                    i64::from(include_archived),
                    cursor_created_at,
                    cursor_id.unwrap_or_default(),
                    fetch_limit,
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, i64>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, i64>(10)?,
                        r.get::<_, String>(11)?,
                        r.get::<_, String>(12)?,
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;

        let has_more = rows.len() > clamped_limit;
        let mut tasks = Vec::with_capacity(rows.len().min(clamped_limit));
        for (
            id,
            pid,
            gid,
            title,
            description,
            acceptance_criteria,
            status,
            assigned_thread_id,
            repair_count,
            archived_at,
            revision,
            created_at,
            updated_at,
        ) in rows.into_iter().take(clamped_limit)
        {
            let deps = self.load_task_dependencies(&id)?;
            tasks.push(json!({
                "id": id,
                "projectId": pid,
                "goalId": gid,
                "title": title,
                "description": description,
                "acceptanceCriteria": acceptance_criteria,
                "status": status,
                "dependsOnTaskIds": deps,
                "assignedThreadId": assigned_thread_id,
                "repairCount": repair_count.max(0),
                "archivedAt": archived_at,
                "revision": revision.max(0),
                "createdAt": created_at,
                "updatedAt": updated_at,
            }));
        }
        let next_cursor = if has_more {
            tasks.last().and_then(|t| {
                encode_cursor(&TaskCursor {
                    created_at: t["createdAt"].as_str()?.to_string(),
                    id: t["id"].as_str()?.to_string(),
                })
            })
        } else {
            None
        };
        Ok((tasks, next_cursor))
    }

    pub fn create_project_agent_task(
        &self,
        project_id: &str,
        goal_id: &str,
        title: &str,
        description: Option<&str>,
        acceptance_criteria: Option<&str>,
        depends_on_task_ids: &[String],
    ) -> Result<Result<Value, String>, SqliteStoreError> {
        if self.get_project_agent_goal(project_id, goal_id)?.is_none() {
            return Ok(Err("Project goal was not found.".to_string()));
        }
        let task_id = Uuid::new_v4().to_string();
        for dep in depends_on_task_ids {
            if self.get_project_agent_task(project_id, dep)?.is_none() {
                return Ok(Err(format!("Dependency task '{dep}' was not found.")));
            }
        }
        if self.has_dependency_cycle(project_id, &task_id, depends_on_task_ids)? {
            return Ok(Err("Task dependencies cannot form a cycle.".to_string()));
        }
        let now = now_iso();
        let status = if depends_on_task_ids.is_empty() {
            "ready"
        } else {
            "planned"
        };
        self.conn.execute(
            "INSERT INTO project_agent_tasks (
               task_id, project_id, goal_id, title, description, acceptance_criteria,
               status, assigned_thread_id, repair_count, archived_at, revision, created_at, updated_at
             ) VALUES (
               ?1, ?2, ?3, ?4, ?5, ?6,
               ?7, NULL, 0, NULL, 1, ?8, ?8
             )",
            params![
                task_id,
                project_id,
                goal_id,
                title,
                description,
                acceptance_criteria,
                status,
                now,
            ],
        )?;
        for dep in depends_on_task_ids {
            self.conn.execute(
                "INSERT OR IGNORE INTO project_agent_task_dependencies (task_id, depends_on_task_id, project_id)
                 VALUES (?1, ?2, ?3)",
                params![task_id, dep, project_id],
            )?;
        }
        let created = self
            .get_project_agent_task(project_id, &task_id)?
            .ok_or_else(|| SqliteStoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))?;
        Ok(Ok(created))
    }

    pub fn update_project_agent_task(
        &self,
        project_id: &str,
        task_id: &str,
        expected_revision: i64,
        title: Option<&str>,
        description: Option<Option<&str>>,
        acceptance_criteria: Option<Option<&str>>,
        status: Option<&str>,
        depends_on_task_ids: Option<&[String]>,
        archived: Option<bool>,
        accept: Option<bool>,
    ) -> Result<Result<Value, String>, SqliteStoreError> {
        let Some(current) = self.get_project_agent_task(project_id, task_id)? else {
            return Ok(Err("Project task was not found.".to_string()));
        };
        let current_rev = current["revision"].as_i64().unwrap_or(0);
        if current_rev != expected_revision {
            return Ok(Err(format!(
                "Project task revision mismatch: expected {expected_revision}, current is {current_rev}."
            )));
        }
        if let Some(deps) = depends_on_task_ids {
            for dep in deps {
                if self.get_project_agent_task(project_id, dep)?.is_none() {
                    return Ok(Err(format!("Dependency task '{dep}' was not found.")));
                }
            }
            if self.has_dependency_cycle(project_id, task_id, deps)? {
                return Ok(Err("Task dependencies cannot form a cycle.".to_string()));
            }
        }
        let now = now_iso();
        let next_rev = current_rev + 1;
        let next_title = title.unwrap_or_else(|| current["title"].as_str().unwrap_or_default());
        let next_desc = match description {
            Some(v) => v.map(ToString::to_string),
            None => current["description"].as_str().map(ToString::to_string),
        };
        let next_ac = match acceptance_criteria {
            Some(v) => v.map(ToString::to_string),
            None => current["acceptanceCriteria"]
                .as_str()
                .map(ToString::to_string),
        };
        let next_status = if accept == Some(true) {
            "done"
        } else {
            status.unwrap_or_else(|| current["status"].as_str().unwrap_or("planned"))
        };
        let next_archived_at = match archived {
            Some(true) => Some(now.clone()),
            Some(false) => None,
            None => current["archivedAt"].as_str().map(ToString::to_string),
        };
        let changed = self.conn.execute(
            "UPDATE project_agent_tasks
             SET title = ?1, description = ?2, acceptance_criteria = ?3, status = ?4,
                 archived_at = ?5, revision = ?6, updated_at = ?7
             WHERE project_id = ?8 AND task_id = ?9 AND revision = ?10",
            params![
                next_title,
                next_desc,
                next_ac,
                next_status,
                next_archived_at,
                next_rev,
                now,
                project_id,
                task_id,
                expected_revision,
            ],
        )?;
        if changed != 1 {
            return Ok(Err(
                "Project task changed before the update could be applied.".to_string(),
            ));
        }
        if let Some(deps) = depends_on_task_ids {
            self.conn.execute(
                "DELETE FROM project_agent_task_dependencies WHERE task_id = ?1",
                params![task_id],
            )?;
            for dep in deps {
                self.conn.execute(
                    "INSERT OR IGNORE INTO project_agent_task_dependencies (task_id, depends_on_task_id, project_id)
                     VALUES (?1, ?2, ?3)",
                    params![task_id, dep, project_id],
                )?;
            }
        }
        let updated = self
            .get_project_agent_task(project_id, task_id)?
            .ok_or_else(|| SqliteStoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))?;
        Ok(Ok(updated))
    }

    pub fn list_project_agent_blockers(
        &self,
        project_id: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT task_id, title, description FROM project_agent_tasks
             WHERE project_id = ?1 AND status = 'blocked' AND archived_at IS NULL
             ORDER BY updated_at DESC LIMIT 25",
        )?;
        let rows = stmt
            .query_map(params![project_id], |r| {
                let task_id: String = r.get(0)?;
                let title: String = r.get(1)?;
                let desc: Option<String> = r.get(2)?;
                let reason = desc
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Task is blocked.")
                    .to_string();
                Ok(json!({
                    "taskId": task_id,
                    "title": title,
                    "reason": reason,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // -----------------------------------------------------------------------
    // Evidence
    // -----------------------------------------------------------------------

    pub fn list_project_agent_evidence(
        &self,
        project_id: &str,
        task_id: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT evidence_id, project_id, task_id, attempt_id, kind, classification,
                    author_kind, author_thread_id, source_thread_id, source_message_id,
                    source_turn_id, summary, created_at
             FROM project_agent_evidence
             WHERE project_id = ?1 AND task_id = ?2
             ORDER BY created_at DESC, evidence_id DESC",
        )?;
        let rows = stmt
            .query_map(params![project_id, task_id], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "projectId": r.get::<_, String>(1)?,
                    "taskId": r.get::<_, Option<String>>(2)?,
                    "attemptId": r.get::<_, Option<String>>(3)?,
                    "kind": r.get::<_, String>(4)?,
                    "classification": r.get::<_, String>(5)?,
                    "authorKind": r.get::<_, String>(6)?,
                    "authorThreadId": r.get::<_, Option<String>>(7)?,
                    "sourceThreadId": r.get::<_, Option<String>>(8)?,
                    "sourceMessageId": r.get::<_, Option<String>>(9)?,
                    "sourceTurnId": r.get::<_, Option<String>>(10)?,
                    "summary": r.get::<_, String>(11)?,
                    "createdAt": r.get::<_, String>(12)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn insert_project_agent_evidence(
        &self,
        project_id: &str,
        task_id: Option<&str>,
        attempt_id: Option<&str>,
        kind: &str,
        classification: &str,
        author_kind: &str,
        author_thread_id: Option<&str>,
        summary: &str,
    ) -> Result<Value, SqliteStoreError> {
        self.insert_project_agent_evidence_from(
            project_id,
            task_id,
            attempt_id,
            kind,
            classification,
            author_kind,
            author_thread_id,
            None,
            None,
            summary,
        )
    }

    /// [`Self::insert_project_agent_evidence`] with the thread the evidence came from.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_project_agent_evidence_from(
        &self,
        project_id: &str,
        task_id: Option<&str>,
        attempt_id: Option<&str>,
        kind: &str,
        classification: &str,
        author_kind: &str,
        author_thread_id: Option<&str>,
        source_thread_id: Option<&str>,
        source_turn_id: Option<&str>,
        summary: &str,
    ) -> Result<Value, SqliteStoreError> {
        let evidence_id = format!("ev-{}", Uuid::new_v4());
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO project_agent_evidence (
               evidence_id, project_id, task_id, attempt_id, kind, classification,
               author_kind, author_thread_id, source_thread_id, source_message_id,
               source_turn_id, summary, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?12, ?10, ?11)",
            params![
                evidence_id,
                project_id,
                task_id,
                attempt_id,
                kind,
                classification,
                author_kind,
                author_thread_id,
                source_thread_id,
                summary,
                now,
                source_turn_id,
            ],
        )?;
        Ok(json!({
            "id": evidence_id,
            "projectId": project_id,
            "taskId": task_id,
            "attemptId": attempt_id,
            "kind": kind,
            "classification": classification,
            "authorKind": author_kind,
            "authorThreadId": author_thread_id,
            "sourceThreadId": source_thread_id,
            "sourceMessageId": Value::Null,
            "sourceTurnId": source_turn_id,
            "summary": summary,
            "createdAt": now,
        }))
    }

    // -----------------------------------------------------------------------
    // Documents (heads + revisions + history)
    // -----------------------------------------------------------------------

    pub fn list_project_agent_documents(
        &self,
        project_id: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT project_id, logical_path, revision, content_hash, disk_hash, conflict_pending, updated_at
             FROM project_agent_document_heads
             WHERE project_id = ?1
             ORDER BY logical_path ASC",
        )?;
        let rows = stmt
            .query_map(params![project_id], |r| {
                Ok(json!({
                    "projectId": r.get::<_, String>(0)?,
                    "logicalPath": r.get::<_, String>(1)?,
                    "revision": r.get::<_, i64>(2)?.max(1),
                    "contentHash": r.get::<_, String>(3)?,
                    "diskHash": r.get::<_, Option<String>>(4)?,
                    "conflictPending": r.get::<_, i64>(5)? != 0,
                    "updatedAt": r.get::<_, String>(6)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(p) = prefix.map(str::trim).filter(|s| !s.is_empty()) {
            Ok(rows
                .into_iter()
                .filter(|v| {
                    v["logicalPath"]
                        .as_str()
                        .is_some_and(|lp| lp.starts_with(p))
                })
                .collect())
        } else {
            Ok(rows)
        }
    }

    pub fn get_project_agent_document_head(
        &self,
        project_id: &str,
        logical_path: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT project_id, logical_path, revision, content_hash, disk_hash, conflict_pending, updated_at
                 FROM project_agent_document_heads
                 WHERE project_id = ?1 AND logical_path = ?2",
                params![project_id, logical_path],
                |r| {
                    Ok(json!({
                        "projectId": r.get::<_, String>(0)?,
                        "logicalPath": r.get::<_, String>(1)?,
                        "revision": r.get::<_, i64>(2)?.max(1),
                        "contentHash": r.get::<_, String>(3)?,
                        "diskHash": r.get::<_, Option<String>>(4)?,
                        "conflictPending": r.get::<_, i64>(5)? != 0,
                        "updatedAt": r.get::<_, String>(6)?,
                    }))
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn read_project_agent_document(
        &self,
        project_id: &str,
        logical_path: &str,
        revision: Option<i64>,
    ) -> Result<Option<Value>, SqliteStoreError> {
        let Some(head) = self.get_project_agent_document_head(project_id, logical_path)? else {
            return Ok(None);
        };
        let target_rev = revision.unwrap_or_else(|| head["revision"].as_i64().unwrap_or(1));
        let doc = self
            .conn
            .query_row(
                "SELECT revision_id, project_id, logical_path, revision, content, content_hash,
                        author_kind, author_thread_id, sources_json, created_at
                 FROM project_agent_documents
                 WHERE project_id = ?1 AND logical_path = ?2 AND revision = ?3",
                params![project_id, logical_path, target_rev],
                |r| {
                    let sources_raw: String = r.get(8)?;
                    Ok(json!({
                        "id": r.get::<_, String>(0)?,
                        "projectId": r.get::<_, String>(1)?,
                        "logicalPath": r.get::<_, String>(2)?,
                        "revision": r.get::<_, i64>(3)?.max(1),
                        "content": r.get::<_, String>(4)?,
                        "contentHash": r.get::<_, String>(5)?,
                        "authorKind": r.get::<_, String>(6)?,
                        "authorThreadId": r.get::<_, Option<String>>(7)?,
                        "sources": serde_json::from_str::<Value>(&sources_raw).unwrap_or_else(|_| json!([])),
                        "createdAt": r.get::<_, String>(9)?,
                    }))
                },
            )
            .optional()?;
        let Some(document) = doc else {
            return Ok(None);
        };
        let mut hist_stmt = self.conn.prepare(
            "SELECT revision, content_hash, author_kind, created_at
             FROM project_agent_documents
             WHERE project_id = ?1 AND logical_path = ?2
             ORDER BY revision DESC LIMIT 50",
        )?;
        let history = hist_stmt
            .query_map(params![project_id, logical_path], |r| {
                Ok(json!({
                    "revision": r.get::<_, i64>(0)?.max(1),
                    "contentHash": r.get::<_, String>(1)?,
                    "authorKind": r.get::<_, String>(2)?,
                    "createdAt": r.get::<_, String>(3)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(json!({
            "head": head,
            "document": document,
            "history": history,
        })))
    }

    pub fn write_project_agent_document(
        &self,
        project_id: &str,
        logical_path: &str,
        expected_revision: Option<i64>,
        content: &str,
        author_kind: &str,
        author_thread_id: Option<&str>,
        sources: &Value,
        disk_hash: Option<&str>,
    ) -> Result<Result<(Value, Value), String>, SqliteStoreError> {
        let existing_head = self.get_project_agent_document_head(project_id, logical_path)?;
        let current_rev = existing_head
            .as_ref()
            .and_then(|h| h["revision"].as_i64())
            .unwrap_or(0);
        if let Some(exp) = expected_revision {
            if exp != current_rev {
                return Ok(Err(format!(
                    "Document '{logical_path}' revision mismatch: expected {exp}, current is {current_rev}."
                )));
            }
        }
        let next_rev = current_rev + 1;
        let revision_id = Uuid::new_v4().to_string();
        let content_hash = sha256_hex(content);
        let sources_json = if sources.is_array() {
            serde_json::to_string(sources).unwrap_or_else(|_| "[]".to_string())
        } else {
            "[]".to_string()
        };
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO project_agent_documents (
               revision_id, project_id, logical_path, revision, content, content_hash,
               author_kind, author_thread_id, sources_json, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                revision_id,
                project_id,
                logical_path,
                next_rev,
                content,
                content_hash,
                author_kind,
                author_thread_id,
                sources_json,
                now,
            ],
        )?;
        let effective_disk_hash = disk_hash.unwrap_or(&content_hash);
        self.conn.execute(
            "INSERT INTO project_agent_document_heads (
               project_id, logical_path, revision, content_hash, disk_hash, conflict_pending, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)
             ON CONFLICT(project_id, logical_path) DO UPDATE SET
               revision = excluded.revision,
               content_hash = excluded.content_hash,
               disk_hash = excluded.disk_hash,
               conflict_pending = 0,
               updated_at = excluded.updated_at",
            params![
                project_id,
                logical_path,
                next_rev,
                content_hash,
                effective_disk_hash,
                now,
            ],
        )?;
        let head = self
            .get_project_agent_document_head(project_id, logical_path)?
            .ok_or_else(|| SqliteStoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))?;
        let doc = json!({
            "id": revision_id,
            "projectId": project_id,
            "logicalPath": logical_path,
            "revision": next_rev,
            "content": content,
            "contentHash": content_hash,
            "authorKind": author_kind,
            "authorThreadId": author_thread_id,
            "sources": serde_json::from_str::<Value>(&sources_json).unwrap_or_else(|_| json!([])),
            "createdAt": now,
        });
        Ok(Ok((doc, head)))
    }

    // -----------------------------------------------------------------------
    // Activity log
    // -----------------------------------------------------------------------

    pub fn append_project_agent_activity(
        &self,
        project_id: &str,
        kind: &str,
        actor_kind: &str,
        actor_thread_id: Option<&str>,
        goal_id: Option<&str>,
        task_id: Option<&str>,
        source: Option<&Value>,
        summary: &str,
    ) -> Result<Value, SqliteStoreError> {
        let next_seq: i64 = self
            .conn
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0) + 1 FROM project_agent_activity WHERE project_id = ?1",
                params![project_id],
                |r| r.get(0),
            )?;
        let activity_id = Uuid::new_v4().to_string();
        let now = now_iso();
        let source_json = source.and_then(|v| serde_json::to_string(v).ok());
        self.conn.execute(
            "INSERT INTO project_agent_activity (
               activity_id, project_id, sequence, kind, actor_kind, actor_thread_id,
               goal_id, task_id, source_json, summary, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                activity_id,
                project_id,
                next_seq,
                kind,
                actor_kind,
                actor_thread_id,
                goal_id,
                task_id,
                source_json,
                summary,
                now,
            ],
        )?;
        Ok(json!({
            "id": activity_id,
            "projectId": project_id,
            "sequence": next_seq,
            "kind": kind,
            "actorKind": actor_kind,
            "actorThreadId": actor_thread_id,
            "goalId": goal_id,
            "taskId": task_id,
            "source": source.cloned().unwrap_or(Value::Null),
            "summary": summary,
            "createdAt": now,
        }))
    }

    pub fn list_project_agent_activity(
        &self,
        project_id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Value>, Option<String>), SqliteStoreError> {
        let clamped_limit = limit.clamp(1, 100);
        let parsed_cursor = cursor.and_then(decode_cursor::<ActivityCursor>);
        let cursor_seq = parsed_cursor.as_ref().and_then(|c| c.sequence);
        let cursor_created = parsed_cursor.as_ref().and_then(|c| c.created_at.clone());
        let cursor_id = parsed_cursor.as_ref().and_then(|c| c.id.clone());
        let fetch_limit = i64::try_from(clamped_limit + 1).unwrap_or(101);

        let mut stmt = self.conn.prepare(
            "SELECT activity_id, project_id, sequence, kind, actor_kind, actor_thread_id,
                    goal_id, task_id, source_json, summary, created_at
             FROM project_agent_activity
             WHERE project_id = ?1
               AND (
                 (?2 IS NOT NULL AND sequence < ?2)
                 OR (
                   ?2 IS NULL
                   AND (
                     ?3 IS NULL
                     OR created_at < ?3
                     OR (created_at = ?3 AND activity_id < ?4)
                   )
                 )
               )
             ORDER BY sequence DESC
             LIMIT ?5",
        )?;
        let rows = stmt
            .query_map(
                params![
                    project_id,
                    cursor_seq,
                    cursor_created,
                    cursor_id.unwrap_or_default(),
                    fetch_limit,
                ],
                |r| {
                    let src_raw: Option<String> = r.get(8)?;
                    let src = src_raw
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .unwrap_or(Value::Null);
                    Ok(json!({
                        "id": r.get::<_, String>(0)?,
                        "projectId": r.get::<_, String>(1)?,
                        "sequence": r.get::<_, i64>(2)?.max(1),
                        "kind": r.get::<_, String>(3)?,
                        "actorKind": r.get::<_, String>(4)?,
                        "actorThreadId": r.get::<_, Option<String>>(5)?,
                        "goalId": r.get::<_, Option<String>>(6)?,
                        "taskId": r.get::<_, Option<String>>(7)?,
                        "source": src,
                        "summary": r.get::<_, String>(9)?,
                        "createdAt": r.get::<_, String>(10)?,
                    }))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;

        let has_more = rows.len() > clamped_limit;
        let items: Vec<Value> = rows.into_iter().take(clamped_limit).collect();
        let next_cursor = if has_more {
            items.last().and_then(|a| {
                encode_cursor(&ActivityCursor {
                    sequence: a["sequence"].as_i64(),
                    created_at: a["createdAt"].as_str().map(ToString::to_string),
                    id: a["id"].as_str().map(ToString::to_string),
                })
            })
        } else {
            None
        };
        Ok((items, next_cursor))
    }

    // -----------------------------------------------------------------------
    // Thread index
    // -----------------------------------------------------------------------

    pub fn list_project_agent_thread_index(
        &self,
        project_id: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT project_id, thread_id, excluded, archived, summary_status, last_updated_at, last_summarized_at
             FROM project_agent_thread_index
             WHERE project_id = ?1
             ORDER BY COALESCE(last_updated_at, '') DESC, thread_id ASC",
        )?;
        let rows = stmt
            .query_map(params![project_id], |r| {
                Ok(json!({
                    "projectId": r.get::<_, String>(0)?,
                    "threadId": r.get::<_, String>(1)?,
                    "excluded": r.get::<_, i64>(2)? != 0,
                    "archived": r.get::<_, i64>(3)? != 0,
                    "summaryStatus": r.get::<_, String>(4)?,
                    "lastUpdatedAt": r.get::<_, Option<String>>(5)?,
                    "lastSummarizedAt": r.get::<_, Option<String>>(6)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_project_agent_thread_index(
        &self,
        project_id: &str,
        thread_id: &str,
        excluded: bool,
        archived: bool,
        summary_status: &str,
        last_updated_at: Option<&str>,
        last_summarized_at: Option<&str>,
    ) -> Result<Value, SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO project_agent_thread_index (
               project_id, thread_id, excluded, archived, summary_status, last_updated_at, last_summarized_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(project_id, thread_id) DO UPDATE SET
               excluded = excluded.excluded,
               archived = excluded.archived,
               summary_status = excluded.summary_status,
               last_updated_at = COALESCE(excluded.last_updated_at, project_agent_thread_index.last_updated_at),
               last_summarized_at = COALESCE(excluded.last_summarized_at, project_agent_thread_index.last_summarized_at)",
            params![
                project_id,
                thread_id,
                i64::from(excluded),
                i64::from(archived),
                summary_status,
                last_updated_at,
                last_summarized_at,
            ],
        )?;
        self.conn
            .query_row(
                "SELECT project_id, thread_id, excluded, archived, summary_status, last_updated_at, last_summarized_at
                 FROM project_agent_thread_index WHERE project_id = ?1 AND thread_id = ?2",
                params![project_id, thread_id],
                |r| {
                    Ok(json!({
                        "projectId": r.get::<_, String>(0)?,
                        "threadId": r.get::<_, String>(1)?,
                        "excluded": r.get::<_, i64>(2)? != 0,
                        "archived": r.get::<_, i64>(3)? != 0,
                        "summaryStatus": r.get::<_, String>(4)?,
                        "lastUpdatedAt": r.get::<_, Option<String>>(5)?,
                        "lastSummarizedAt": r.get::<_, Option<String>>(6)?,
                    }))
                },
            )
            .map_err(Into::into)
    }

    pub fn backfill_project_agent_thread_index(
        &self,
        project_id: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let now = now_iso();
        let mut upserted = Vec::new();
        for entry in self
            .list_project_agent_thread_index(project_id)?
            .iter()
            .filter(|row| row["excluded"] == false && row["summaryStatus"] == "pending")
            .take(PROJECT_AGENT_INITIAL_SUMMARY_THREAD_COUNT)
        {
            upserted.push(self.upsert_project_agent_thread_index(
                project_id,
                entry["threadId"].as_str().expect("thread index id"),
                false,
                entry["archived"] == true,
                "covered",
                entry["lastUpdatedAt"].as_str(),
                Some(&now),
            )?);
        }
        Ok(upserted)
    }

    // -----------------------------------------------------------------------
    // Digests
    // -----------------------------------------------------------------------

    pub fn get_project_agent_digest(
        &self,
        project_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT project_id, summary, focus_items_json, coverage_from_sequence,
                        coverage_to_sequence, historical_coverage, summarized_thread_count,
                        pending_thread_count, generation_state, generated_at, last_good_at, last_error
                 FROM project_agent_digests WHERE project_id = ?1",
                params![project_id],
                |r| {
                    let focus_raw: String = r.get(2)?;
                    let focus = serde_json::from_str::<Vec<Value>>(&focus_raw).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(error))
                    })?;
                    Ok(json!({
                        "projectId": r.get::<_, String>(0)?,
                        "summary": r.get::<_, String>(1)?,
                        "focusItems": focus,
                        "coverageFromSequence": r.get::<_, i64>(3)?.max(0),
                        "coverageToSequence": r.get::<_, i64>(4)?.max(0),
                        "historicalCoverage": r.get::<_, String>(5)?,
                        "summarizedThreadCount": r.get::<_, i64>(6)?.max(0),
                        "pendingThreadCount": r.get::<_, i64>(7)?.max(0),
                        "generationState": r.get::<_, String>(8)?,
                        "generatedAt": r.get::<_, Option<String>>(9)?,
                        "lastGoodAt": r.get::<_, Option<String>>(10)?,
                        "lastError": r.get::<_, Option<String>>(11)?,
                    }))
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn refresh_project_agent_digest(
        &self,
        project_id: &str,
        summarized_count: i64,
        pending_count: i64,
        generation: Result<(String, Vec<Value>), String>,
    ) -> Result<Value, SqliteStoreError> {
        let now = now_iso();
        let historical_coverage = if pending_count == 0 {
            "complete"
        } else {
            "partial"
        };
        let previous = self.get_project_agent_digest(project_id)?;
        let mut focus_items: Vec<Value> = previous
            .iter()
            .filter_map(|digest| digest["focusItems"].as_array())
            .flatten()
            .filter(|item| item["pinned"] == true)
            .cloned()
            .collect();
        let pinned_json = json!(focus_items).to_string();
        let latest_seq: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM project_agent_activity WHERE project_id = ?1 AND kind != 'wake-skipped'",
            params![project_id],
            |r| r.get(0),
        )?;
        let error = generation.as_ref().err().cloned();
        let summary = match generation {
            Ok((summary, generated)) => {
                for item in generated {
                    if !focus_items.iter().any(|pin| pin["id"] == item["id"]) {
                        focus_items.push(item);
                    }
                }
                summary
            }
            Err(_)
                if previous
                    .as_ref()
                    .is_some_and(|row| !row["lastGoodAt"].is_null()) =>
            {
                let previous = previous.as_ref().unwrap();
                focus_items = previous["focusItems"].as_array().unwrap().clone();
                previous["summary"].as_str().unwrap().to_owned()
            }
            Err(_) => {
                // No successful digest yet. Show local task coverage while retaining the failure.
                let (tasks, _) =
                    self.list_project_agent_tasks(project_id, None, None, 20, false)?;
                for task in tasks.iter().take(5) {
                    if let (Some(tid), Some(title), Some(status)) = (
                        task["id"].as_str(),
                        task["title"].as_str(),
                        task["status"].as_str(),
                    ) {
                        let id = format!("focus-{tid}");
                        if status != "done"
                            && status != "cancelled"
                            && !focus_items.iter().any(|item| item["id"] == id)
                        {
                            let kind = if status == "blocked" {
                                "blocker"
                            } else {
                                "task"
                            };
                            focus_items.push(json!({
                                "id": id,
                                "title": title,
                                "kind": kind,
                                "pinned": false,
                                "taskId": tid,
                            }));
                        }
                    }
                }
                if focus_items.is_empty() {
                    format!(
                        "Project state refreshed ({summarized_count} covered, {pending_count} pending threads)."
                    )
                } else {
                    format!(
                        "{} active focus item(s); {summarized_count} covered and {pending_count} pending thread(s).",
                        focus_items.len()
                    )
                }
            }
        };
        let focus_json = Value::Array(focus_items).to_string();
        let state = if error.is_some() { "failed" } else { "idle" };
        self.conn.execute(
            "INSERT INTO project_agent_digests (
               project_id, summary, focus_items_json, coverage_from_sequence, coverage_to_sequence,
               historical_coverage, summarized_thread_count, pending_thread_count, generation_state,
               generated_at, last_good_at, last_error, pinned_focus_json
             ) VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6, ?7, ?10, ?8, ?8, ?11, ?9)
             ON CONFLICT(project_id) DO UPDATE SET
               summary = excluded.summary,
               focus_items_json = excluded.focus_items_json,
               pinned_focus_json = excluded.pinned_focus_json,
               coverage_to_sequence = excluded.coverage_to_sequence,
               historical_coverage = excluded.historical_coverage,
               summarized_thread_count = excluded.summarized_thread_count,
               pending_thread_count = excluded.pending_thread_count,
               generation_state = excluded.generation_state,
               generated_at = COALESCE(excluded.generated_at, project_agent_digests.generated_at),
               last_good_at = COALESCE(excluded.last_good_at, project_agent_digests.last_good_at),
               last_error = excluded.last_error",
            params![
                project_id,
                summary,
                focus_json,
                latest_seq.max(0),
                historical_coverage,
                summarized_count,
                pending_count,
                error.is_none().then_some(now),
                pinned_json,
                state,
                error,
            ],
        )?;
        self.get_project_agent_digest(project_id)?
            .ok_or_else(|| SqliteStoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))
    }

    // -----------------------------------------------------------------------
    // Managed workers & Hub work items
    // -----------------------------------------------------------------------

    /// The hub project whose coordinator runs in `thread_id`.
    pub fn project_agent_coordinator_project(
        &self,
        thread_id: &str,
    ) -> Result<Option<String>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT project_id FROM project_agent_configs WHERE coordinator_thread_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Whether `thread_id` coordinates a group that is running: enabled, and neither paused nor
    /// archived.
    pub fn is_active_project_agent_coordinator(
        &self,
        thread_id: &str,
    ) -> Result<bool, SqliteStoreError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_agent_configs
             WHERE coordinator_thread_id = ?1 AND enabled = 1
               AND paused_at IS NULL AND archived_at IS NULL)",
            params![thread_id],
            |r| r.get(0),
        )?)
    }

    /// The hub project that manages `thread_id` as a worker (TypeScript
    /// `findManagedWorkerByThread`).
    pub fn project_agent_managed_worker_project(
        &self,
        thread_id: &str,
    ) -> Result<Option<String>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT project_id FROM project_agent_managed_workers WHERE thread_id = ?1 LIMIT 1",
                params![thread_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// TypeScript `findTaskByAssignedThread`: the task most recently updated for `thread_id`,
    /// as `(task_id, project_id)`.
    pub fn project_agent_task_for_thread(
        &self,
        thread_id: &str,
    ) -> Result<Option<(String, String)>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT task_id, project_id FROM project_agent_tasks
                 WHERE assigned_thread_id = ?1
                 ORDER BY updated_at DESC
                 LIMIT 1",
                params![thread_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(Into::into)
    }

    /// TypeScript `readDocumentRevisions`: the latest revision of each named document.
    pub fn read_project_agent_latest_documents(
        &self,
        project_id: &str,
        logical_paths: &[String],
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut out = Vec::new();
        for logical_path in logical_paths {
            if let Some(read) = self.read_project_agent_document(project_id, logical_path, None)? {
                out.push(read["document"].clone());
            }
        }
        Ok(out)
    }

    /// TypeScript `markDocumentDiskSynced`.
    pub fn mark_project_agent_document_disk_synced(
        &self,
        project_id: &str,
        logical_path: &str,
        disk_hash: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE project_agent_document_heads SET disk_hash = ?3, updated_at = ?4
             WHERE project_id = ?1 AND logical_path = ?2",
            params![project_id, logical_path, disk_hash, now_iso()],
        )?;
        Ok(())
    }

    /// TypeScript `deleteDocument`: every revision and the head.
    pub fn delete_project_agent_document(
        &self,
        project_id: &str,
        logical_path: &str,
    ) -> Result<(), SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        self.conn.execute(
            "DELETE FROM project_agent_documents WHERE project_id = ?1 AND logical_path = ?2",
            params![project_id, logical_path],
        )?;
        self.conn.execute(
            "DELETE FROM project_agent_document_heads WHERE project_id = ?1 AND logical_path = ?2",
            params![project_id, logical_path],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The project of task `task_id` (TypeScript `getTask` reads a task by id alone).
    pub fn project_agent_task_project(
        &self,
        task_id: &str,
    ) -> Result<Option<String>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT project_id FROM project_agent_tasks WHERE task_id = ?1",
                params![task_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// TypeScript `reportResult`'s `saveManagedWorkerMonitor`: the worker's structured summary,
    /// quoted by its settle row and the batch roll-up.
    pub fn record_project_agent_worker_result(
        &self,
        thread_id: &str,
        summary: &str,
        now: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE project_agent_managed_workers
             SET result_summary = ?2, result_at = ?3, updated_at = ?3
             WHERE rowid = (
               SELECT rowid FROM project_agent_managed_workers WHERE thread_id = ?1 LIMIT 1
             )",
            params![thread_id, summary, now],
        )?;
        Ok(())
    }

    /// The hub project of the task assigned to `thread_id` (TypeScript
    /// `findTaskByAssignedThread`).
    pub fn project_agent_task_project_for_thread(
        &self,
        thread_id: &str,
    ) -> Result<Option<String>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT project_id FROM project_agent_tasks WHERE assigned_thread_id = ?1 LIMIT 1",
                params![thread_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_project_agent_managed_workers(
        &self,
        project_id: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        self.select_project_agent_managed_workers(
            "WHERE project_id = ?1 ORDER BY created_at ASC, thread_id ASC",
            &[&project_id],
        )
    }

    /// One creation batch's workers (TypeScript `listManagedWorkersByBatch`).
    pub fn list_project_agent_managed_workers_by_batch(
        &self,
        project_id: &str,
        batch_id: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        self.select_project_agent_managed_workers(
            "WHERE project_id = ?1 AND batch_id = ?2 ORDER BY created_at ASC, thread_id ASC",
            &[&project_id, &batch_id],
        )
    }

    /// TypeScript `findManagedWorkerByThread`.
    pub fn find_project_agent_managed_worker_by_thread(
        &self,
        thread_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        Ok(self
            .select_project_agent_managed_workers("WHERE thread_id = ?1 LIMIT 1", &[&thread_id])?
            .into_iter()
            .next())
    }

    fn select_project_agent_managed_workers(
        &self,
        filter: &str,
        args: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT project_id, thread_id, batch_id, request_id, title, task_id,
                    settled_at, settle_outcome, waiting_since, stuck_kind, stuck_since,
                    task_prompt, recovery_episode, recovery_step, nudge_at, recoveries_used,
                    needs_you, needs_you_at, active_turn_origin, active_turn_command_id,
                    result_summary, result_at, created_at, updated_at
             FROM project_agent_managed_workers {filter}"
        ))?;
        let rows = stmt
            .query_map(args, |r| {
                Ok(json!({
                    "projectId": r.get::<_, String>(0)?,
                    "threadId": r.get::<_, String>(1)?,
                    "batchId": r.get::<_, String>(2)?,
                    "requestId": r.get::<_, String>(3)?,
                    "title": r.get::<_, String>(4)?,
                    "taskId": r.get::<_, Option<String>>(5)?,
                    "settledAt": r.get::<_, Option<String>>(6)?,
                    "settleOutcome": r.get::<_, Option<String>>(7)?,
                    "waitingSince": r.get::<_, Option<String>>(8)?,
                    "stuckKind": r.get::<_, Option<String>>(9)?,
                    "stuckSince": r.get::<_, Option<String>>(10)?,
                    "taskPrompt": r.get::<_, Option<String>>(11)?,
                    "recoveryEpisode": r.get::<_, Option<String>>(12)?,
                    "recoveryStep": r.get::<_, i64>(13)?,
                    "nudgeAt": r.get::<_, Option<String>>(14)?,
                    "recoveriesUsed": r.get::<_, i64>(15)?,
                    "needsYou": r.get::<_, i64>(16)? != 0,
                    "needsYouAt": r.get::<_, Option<String>>(17)?,
                    "activeTurnOrigin": r.get::<_, Option<String>>(18)?,
                    "activeTurnCommandId": r.get::<_, Option<String>>(19)?,
                    "resultSummary": r.get::<_, Option<String>>(20)?,
                    "resultAt": r.get::<_, Option<String>>(21)?,
                    "createdAt": r.get::<_, String>(22)?,
                    "updatedAt": r.get::<_, String>(23)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// TypeScript `saveManagedWorkerMonitor`: writes the monitor-owned columns of `worker`
    /// only when the row still carries `expected_updated_at`. `false` on a compare miss.
    pub fn save_project_agent_managed_worker_monitor(
        &self,
        worker: &Value,
        expected_updated_at: &str,
    ) -> Result<bool, SqliteStoreError> {
        let text = |key: &str| worker[key].as_str().map(ToString::to_string);
        let changed = self.conn.execute(
            "UPDATE project_agent_managed_workers SET
               settled_at = ?1, settle_outcome = ?2, waiting_since = ?3, stuck_kind = ?4,
               stuck_since = ?5, task_prompt = COALESCE(?6, task_prompt),
               recovery_episode = ?7, recovery_step = ?8, nudge_at = ?9, recoveries_used = ?10,
               needs_you = ?11, needs_you_at = ?12, active_turn_origin = ?13,
               active_turn_command_id = ?14, result_summary = ?15, result_at = ?16,
               updated_at = ?17
             WHERE thread_id = ?18 AND updated_at = ?19",
            params![
                text("settledAt"),
                text("settleOutcome"),
                text("waitingSince"),
                text("stuckKind"),
                text("stuckSince"),
                text("taskPrompt"),
                text("recoveryEpisode"),
                worker["recoveryStep"].as_i64().unwrap_or(0),
                text("nudgeAt"),
                worker["recoveriesUsed"].as_i64().unwrap_or(0),
                i64::from(worker["needsYou"] == true),
                text("needsYouAt"),
                text("activeTurnOrigin"),
                text("activeTurnCommandId"),
                text("resultSummary"),
                text("resultAt"),
                text("updatedAt"),
                text("threadId"),
                expected_updated_at,
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn resolve_project_agent_managed_worker(
        &self,
        project_id: &str,
        thread_id: &str,
        action: &str,
    ) -> Result<bool, SqliteStoreError> {
        let now = now_iso();
        let changed = if action == "stop" {
            self.conn.execute(
                "UPDATE project_agent_managed_workers
                 SET settled_at = COALESCE(settled_at, ?1),
                     settle_outcome = COALESCE(settle_outcome, 'stopped'),
                     needs_you = 0,
                     needs_you_at = NULL,
                     updated_at = ?1
                 WHERE project_id = ?2 AND thread_id = ?3",
                params![now, project_id, thread_id],
            )?
        } else {
            self.conn.execute(
                "UPDATE project_agent_managed_workers
                 SET settled_at = NULL,
                     settle_outcome = NULL,
                     stuck_kind = NULL,
                     stuck_since = NULL,
                     needs_you = 0,
                     needs_you_at = NULL,
                     recoveries_used = recoveries_used + 1,
                     active_turn_origin = 'ladder',
                     updated_at = ?1
                 WHERE project_id = ?2 AND thread_id = ?3",
                params![now, project_id, thread_id],
            )?
        };
        Ok(changed > 0)
    }

    pub fn list_project_agent_work_items(
        &self,
        project_id: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT record_json FROM project_agent_work_items
             WHERE project_id = ?1 ORDER BY sequence ASC",
        )?;
        let rows = stmt
            .query_map(params![project_id], |r| {
                let raw: String = r.get(0)?;
                Ok(serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| json!({})))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

// ---------------------------------------------------------------------------
// Coordinator wakes: event inbox, keyset cursor, and claim receipts
// (TypeScript `ProjectAgentRepository` inbox/cursor/receipt queries).
// ---------------------------------------------------------------------------

/// Which hub a thread event belongs to, and how the thread relates to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectAgentWakeRoute {
    pub project_id: String,
    /// Task the thread is assigned to, if any.
    pub task_id: Option<String>,
    /// A task-assigned thread or a recorded managed worker.
    pub managed_worker: bool,
    /// The thread is a hub's coordinator.
    pub coordinator: bool,
}

/// One row of `project_agent_event_inbox`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectAgentInboxEvent {
    pub id: String,
    pub project_id: String,
    pub source_thread_id: String,
    pub source_event_id: String,
    pub event_type: String,
    pub task_id: Option<String>,
    pub eligible_wake: bool,
    pub created_at: String,
}

/// `project_agent_cursors` row; the default is a hub that never processed an event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectAgentWakeCursor {
    pub processed_through_inbox_id: Option<String>,
    pub processed_through_created_at: Option<String>,
    pub frozen_from_inbox_id: Option<String>,
    pub frozen_to_inbox_id: Option<String>,
    pub coordinator_busy: bool,
    pub coordinator_busy_since: Option<String>,
}

fn decode_inbox_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectAgentInboxEvent> {
    Ok(ProjectAgentInboxEvent {
        id: r.get(0)?,
        project_id: r.get(1)?,
        source_thread_id: r.get(2)?,
        source_event_id: r.get(3)?,
        event_type: r.get(4)?,
        task_id: r.get(5)?,
        eligible_wake: r.get::<_, i64>(6)? != 0,
        created_at: r.get(7)?,
    })
}

const INBOX_SELECT: &str =
    "SELECT inbox_id, project_id, source_thread_id, source_event_id, event_type,
            task_id, eligible_wake, created_at
     FROM project_agent_event_inbox";

impl SqliteStore {
    /// Resolves a thread to its hub: an assigned task first, then a managed worker row, then a
    /// coordinator config, then the thread's own project (TypeScript `ingestSettledThreadEvent`).
    pub fn resolve_project_agent_wake_route(
        &self,
        thread_id: &str,
    ) -> Result<Option<ProjectAgentWakeRoute>, SqliteStoreError> {
        let task: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT project_id, task_id FROM project_agent_tasks
                 WHERE assigned_thread_id = ?1
                 ORDER BY updated_at DESC, task_id DESC LIMIT 1",
                params![thread_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let worker: Option<String> = self
            .conn
            .query_row(
                "SELECT project_id FROM project_agent_managed_workers WHERE thread_id = ?1
                 ORDER BY updated_at DESC LIMIT 1",
                params![thread_id],
                |r| r.get(0),
            )
            .optional()?;
        let coordinator: Option<String> = self
            .conn
            .query_row(
                "SELECT project_id FROM project_agent_configs WHERE coordinator_thread_id = ?1
                 LIMIT 1",
                params![thread_id],
                |r| r.get(0),
            )
            .optional()?;
        let thread_project: Option<String> = self
            .conn
            .query_row(
                "SELECT project_id FROM projection_threads WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )
            .optional()?;
        let project_id = task
            .as_ref()
            .map(|(project, _)| project.clone())
            .or_else(|| worker.clone())
            .or_else(|| coordinator.clone())
            .or(thread_project);
        Ok(project_id.map(|project_id| ProjectAgentWakeRoute {
            project_id,
            managed_worker: task.is_some() || worker.is_some(),
            task_id: task.map(|(_, task_id)| task_id),
            coordinator: coordinator.is_some(),
        }))
    }

    /// Records one thread event; `false` when the source event was already recorded.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_project_agent_inbox_event(
        &self,
        project_id: &str,
        source_thread_id: &str,
        source_event_id: &str,
        event_type: &str,
        task_id: Option<&str>,
        eligible_wake: bool,
        created_at: &str,
    ) -> Result<bool, SqliteStoreError> {
        let inbox_id = Uuid::new_v4().to_string();
        let inserted = self.conn.execute(
            "INSERT INTO project_agent_event_inbox (
               inbox_id, project_id, source_thread_id, source_event_id, event_type, task_id,
               eligible_wake, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (source_event_id) DO NOTHING",
            params![
                inbox_id,
                project_id,
                source_thread_id,
                source_event_id,
                event_type,
                task_id,
                i64::from(eligible_wake),
                created_at
            ],
        )?;
        Ok(inserted > 0)
    }

    /// Inbox rows after the keyset position `(after_created_at, after_id)`, oldest first.
    pub fn list_project_agent_inbox_after(
        &self,
        project_id: &str,
        after_created_at: Option<&str>,
        after_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ProjectAgentInboxEvent>, SqliteStoreError> {
        let sql = format!(
            "{INBOX_SELECT}
             WHERE project_id = ?1
               AND (?2 IS NULL OR created_at > ?2 OR (created_at = ?2 AND inbox_id > ?3))
             ORDER BY created_at ASC, inbox_id ASC
             LIMIT ?4"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(
                params![
                    project_id,
                    after_created_at,
                    after_id.unwrap_or(""),
                    i64::try_from(limit).unwrap_or(i64::MAX)
                ],
                decode_inbox_row,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_project_agent_inbox_event(
        &self,
        project_id: &str,
        inbox_id: &str,
    ) -> Result<Option<ProjectAgentInboxEvent>, SqliteStoreError> {
        let sql = format!("{INBOX_SELECT} WHERE project_id = ?1 AND inbox_id = ?2");
        self.conn
            .query_row(&sql, params![project_id, inbox_id], decode_inbox_row)
            .optional()
            .map_err(Into::into)
    }

    pub fn get_project_agent_wake_cursor(
        &self,
        project_id: &str,
    ) -> Result<ProjectAgentWakeCursor, SqliteStoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT processed_through_inbox_id, processed_through_created_at,
                        frozen_from_inbox_id, frozen_to_inbox_id, coordinator_busy,
                        coordinator_busy_since
                 FROM project_agent_cursors WHERE project_id = ?1",
                params![project_id],
                |r| {
                    Ok(ProjectAgentWakeCursor {
                        processed_through_inbox_id: r.get(0)?,
                        processed_through_created_at: r.get(1)?,
                        frozen_from_inbox_id: r.get(2)?,
                        frozen_to_inbox_id: r.get(3)?,
                        coordinator_busy: r.get::<_, i64>(4)? == 1,
                        coordinator_busy_since: r.get(5)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_default())
    }

    pub fn save_project_agent_wake_cursor(
        &self,
        project_id: &str,
        cursor: &ProjectAgentWakeCursor,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO project_agent_cursors (
               project_id, processed_through_inbox_id, processed_through_created_at,
               frozen_from_inbox_id, frozen_to_inbox_id,
               coordinator_busy, coordinator_busy_since, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (project_id) DO UPDATE SET
               processed_through_inbox_id = excluded.processed_through_inbox_id,
               processed_through_created_at = excluded.processed_through_created_at,
               frozen_from_inbox_id = excluded.frozen_from_inbox_id,
               frozen_to_inbox_id = excluded.frozen_to_inbox_id,
               coordinator_busy = excluded.coordinator_busy,
               coordinator_busy_since = excluded.coordinator_busy_since,
               updated_at = excluded.updated_at",
            params![
                project_id,
                cursor.processed_through_inbox_id,
                cursor.processed_through_created_at,
                cursor.frozen_from_inbox_id,
                cursor.frozen_to_inbox_id,
                i64::from(cursor.coordinator_busy),
                cursor.coordinator_busy_since,
                now_iso()
            ],
        )?;
        Ok(())
    }

    /// A receipt of this hub with when it was written (TypeScript `getReceipt`).
    pub fn get_project_agent_receipt_with_time(
        &self,
        request_id: &str,
        project_id: &str,
    ) -> Result<Option<(Value, String)>, SqliteStoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT result_json, created_at FROM project_agent_receipts
                 WHERE request_id = ?1 AND project_id = ?2",
                params![request_id, project_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        Ok(row.map(|(raw, created_at)| {
            (
                serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null),
                created_at,
            )
        }))
    }

    /// Counts one automatic coordinator continuation against the goal (compare-and-set on
    /// `revision`). Returns whether the row changed.
    pub fn increment_project_agent_goal_continuation(
        &self,
        project_id: &str,
        goal_id: &str,
        expected_revision: i64,
    ) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE project_agent_goals
             SET continuation_count = continuation_count + 1, revision = revision + 1,
                 updated_at = ?1
             WHERE project_id = ?2 AND goal_id = ?3 AND revision = ?4",
            params![now_iso(), project_id, goal_id, expected_revision],
        )?;
        Ok(changed > 0)
    }

    /// The newest run of an automation: `(run_id, created_at, turn_started)`, where
    /// `turn_started` says its turn reached the thread projection (the dispatch landed).
    pub fn latest_automation_run_launch(
        &self,
        automation_id: &str,
    ) -> Result<Option<(String, String, bool)>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT r.run_id, r.created_at,
                        EXISTS (
                          SELECT 1 FROM projection_turns t
                          WHERE t.thread_id = r.thread_id AND r.message_id IS NOT NULL
                            AND t.pending_message_id = r.message_id
                        )
                 FROM automation_runs r
                 WHERE r.automation_id = ?1
                 ORDER BY r.created_at DESC, r.run_id DESC LIMIT 1",
                params![automation_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0)),
            )
            .optional()
            .map_err(Into::into)
    }

    /// The thread's newest finished turn: `(completed_at, started_by_automation_run)`.
    pub fn latest_completed_turn_origin(
        &self,
        thread_id: &str,
    ) -> Result<Option<(String, bool)>, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT t.completed_at,
                        EXISTS (
                          SELECT 1 FROM automation_runs r
                          WHERE t.pending_message_id IS NOT NULL
                            AND r.message_id = t.pending_message_id
                        )
                 FROM projection_turns t
                 WHERE t.thread_id = ?1 AND t.turn_id IS NOT NULL AND t.completed_at IS NOT NULL
                 ORDER BY t.row_id DESC LIMIT 1",
                params![thread_id],
                |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Hubs whose coordinator is enabled.
    pub fn list_enabled_project_agent_project_ids(&self) -> Result<Vec<String>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT project_id FROM project_agent_configs WHERE enabled = 1 ORDER BY project_id",
        )?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_keep_a_valid_pause_percent_only() {
        let pause = |raw: &str| normalize_limits(raw).get("pauseAtUsagePercent").cloned();
        assert_eq!(pause(r#"{"pauseAtUsagePercent":90}"#), Some(json!(90)));
        assert_eq!(pause(r#"{"pauseAtUsagePercent":0}"#), None);
        assert_eq!(pause(r#"{"pauseAtUsagePercent":101}"#), None);
        assert_eq!(pause("{}"), None);
    }

    #[test]
    fn wake_inbox_cursor_receipts_and_routes() {
        let store = open_migrated();
        let now = "2026-01-01T00:00:00.000Z";
        assert!(store
            .insert_project_agent_inbox_event("grp", "t-1", "1:a", "worker.error", None, true, now)
            .unwrap());
        // The same source event is recorded once.
        assert!(!store
            .insert_project_agent_inbox_event("grp", "t-1", "1:a", "worker.error", None, true, now)
            .unwrap());
        store
            .insert_project_agent_inbox_event(
                "grp",
                "t-2",
                "2:b",
                "thread.session-set",
                Some("task-1"),
                false,
                "2026-01-01T00:00:01.000Z",
            )
            .unwrap();
        let all = store
            .list_project_agent_inbox_after("grp", None, None, 50)
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].source_event_id, "1:a");
        assert!(all[0].eligible_wake);
        assert_eq!(all[1].task_id.as_deref(), Some("task-1"));
        let after = store
            .list_project_agent_inbox_after("grp", Some(&all[0].created_at), Some(&all[0].id), 50)
            .unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].source_event_id, "2:b");
        assert_eq!(
            store
                .get_project_agent_inbox_event("grp", &all[1].id)
                .unwrap()
                .unwrap()
                .event_type,
            "thread.session-set"
        );

        assert_eq!(
            store.get_project_agent_wake_cursor("grp").unwrap(),
            ProjectAgentWakeCursor::default()
        );
        let cursor = ProjectAgentWakeCursor {
            processed_through_inbox_id: Some(all[0].id.clone()),
            processed_through_created_at: Some(all[0].created_at.clone()),
            frozen_from_inbox_id: Some("x".into()),
            frozen_to_inbox_id: Some("y".into()),
            coordinator_busy: true,
            coordinator_busy_since: Some(now.into()),
        };
        store
            .save_project_agent_wake_cursor("grp", &cursor)
            .unwrap();
        assert_eq!(store.get_project_agent_wake_cursor("grp").unwrap(), cursor);

        store
            .put_project_agent_receipt("wake:grp:a:b", "grp", "wake", &json!({ "runId": "r-1" }))
            .unwrap();
        let (result, created_at) = store
            .get_project_agent_receipt_with_time("wake:grp:a:b", "grp")
            .unwrap()
            .unwrap();
        assert_eq!(result["runId"], "r-1");
        assert!(!created_at.is_empty());
        assert!(store
            .get_project_agent_receipt_with_time("wake:grp:a:b", "other")
            .unwrap()
            .is_none());

        assert!(store
            .resolve_project_agent_wake_route("nobody")
            .unwrap()
            .is_none());
    }

    fn open_migrated() -> SqliteStore {
        let store = SqliteStore::open_in_memory().expect("open");
        store.run_migrations().expect("migrate");
        store
    }

    #[test]
    fn repository_link_events_only_record_changes() {
        let store = open_migrated();
        for (link, verb) in [(true, "Linked"), (false, "Unlinked")] {
            let update = || {
                store
                    .update_project_agent_link("grp-1", "repo-1", link, "Demo")
                    .unwrap()
            };
            assert_eq!(
                update().unwrap()["summary"],
                format!("{verb} repository Demo")
            );
            assert!(update().is_none());
        }
        assert_eq!(
            store
                .list_project_agent_activity("grp-1", None, 10)
                .unwrap()
                .0
                .len(),
            2
        );
    }
    #[test]
    fn config_goals_tasks_evidence_documents_activity_and_thread_index() {
        let store = open_migrated();
        let cfg = store
            .upsert_project_agent_config_full(
                &ProjectAgentConfigFullParams {
                    project_id: "grp-1".into(),
                    coordinator_thread_id: "coord-1".into(),
                    coordinator_name: "Lead".into(),
                    coordinator_model_selection_json: r#"{"provider":"codex","model":"gpt-5.4"}"#
                        .into(),
                    coordinator_provider_options_json: None,
                    worker_routing_json: None,
                    limits_json: default_project_agent_limits_json().to_string(),
                    capture_enabled: true,
                    enabled: true,
                    automation_id: None,
                    goal: Some("Ship v2".into()),
                    icon: None,
                    coordinator_icon: None,
                    coordinator_color: None,
                    auto_memory_enabled: false,
                    library_path: None,
                    library_remote_url: None,
                    library_push_on_change: false,
                },
                None,
            )
            .expect("sql")
            .expect("ok");
        assert_eq!(cfg.revision, 1);

        store
            .link_project_agent_project("grp-1", "repo-1")
            .expect("link");
        assert_eq!(
            store
                .list_project_agent_linked_projects("grp-1")
                .expect("linked"),
            vec!["repo-1".to_string()]
        );

        let goal = store
            .create_project_agent_goal(
                "grp-1",
                "Finish migration",
                Some("All tests pass"),
                &default_project_agent_limits_json().to_string(),
            )
            .expect("sql")
            .expect("goal");
        let goal_id = goal["id"].as_str().unwrap().to_string();

        // Duplicate open goal rejected.
        assert!(store
            .create_project_agent_goal(
                "grp-1",
                "Second goal",
                None,
                &default_project_agent_limits_json().to_string(),
            )
            .expect("sql")
            .is_err());

        let t1 = store
            .create_project_agent_task("grp-1", &goal_id, "Task 1", None, None, &[])
            .expect("sql")
            .expect("t1");
        let t1_id = t1["id"].as_str().unwrap().to_string();
        let t2 = store
            .create_project_agent_task(
                "grp-1",
                &goal_id,
                "Task 2",
                Some("Depends on 1"),
                None,
                std::slice::from_ref(&t1_id),
            )
            .expect("sql")
            .expect("t2");
        let t2_id = t2["id"].as_str().unwrap().to_string();
        assert_eq!(t2["dependsOnTaskIds"][0], t1_id);

        // Cycle detection rejects t1 -> t2 when t2 -> t1.
        assert!(store
            .update_project_agent_task(
                "grp-1",
                &t1_id,
                1,
                None,
                None,
                None,
                None,
                Some(std::slice::from_ref(&t2_id)),
                None,
                None,
            )
            .expect("sql")
            .is_err());

        // Pagination cursor works cleanly.
        let (page1, cursor1) = store
            .list_project_agent_tasks("grp-1", Some(&goal_id), None, 1, false)
            .expect("page1");
        assert_eq!(page1.len(), 1);
        assert!(cursor1.is_some());
        let (page2, cursor2) = store
            .list_project_agent_tasks("grp-1", Some(&goal_id), cursor1.as_deref(), 1, false)
            .expect("page2");
        assert_eq!(page2.len(), 1);
        assert!(cursor2.is_none());
        assert_ne!(page1[0]["id"], page2[0]["id"]);

        // Evidence
        store
            .insert_project_agent_evidence(
                "grp-1",
                Some(&t1_id),
                None,
                "test",
                "observed",
                "user",
                None,
                "Unit tests green",
            )
            .expect("evidence");
        let evs = store
            .list_project_agent_evidence("grp-1", &t1_id)
            .expect("list evidence");
        assert_eq!(evs.len(), 1);

        // Documents + revisions
        let (doc1, _head1) = store
            .write_project_agent_document(
                "grp-1",
                "instructions.md",
                Some(0),
                "# Instructions v1",
                "user",
                None,
                &json!([]),
                None,
            )
            .expect("sql")
            .expect("write1");
        assert_eq!(doc1["revision"], 1);
        let read = store
            .read_project_agent_document("grp-1", "instructions.md", None)
            .expect("read")
            .expect("some");
        assert_eq!(read["document"]["content"], "# Instructions v1");
        assert_eq!(read["history"].as_array().unwrap().len(), 1);

        // Activity
        let a1 = store
            .append_project_agent_activity(
                "grp-1",
                "goal-started",
                "user",
                None,
                Some(&goal_id),
                None,
                None,
                "Started goal",
            )
            .expect("act1");
        assert_eq!(a1["sequence"], 1);
        let (acts, _) = store
            .list_project_agent_activity("grp-1", None, 10)
            .expect("list act");
        assert_eq!(acts.len(), 1);

        // Thread index & digest
        store
            .upsert_project_agent_thread_index("grp-1", "t-1", false, false, "pending", None, None)
            .expect("idx");
        assert_eq!(
            store
                .list_project_agent_thread_index("grp-1")
                .expect("list idx")
                .len(),
            1
        );
        store
            .append_project_agent_activity(
                "grp-1",
                "wake-skipped",
                "system",
                None,
                None,
                None,
                None,
                "Skipped",
            )
            .unwrap();
        let (_, covered, pending) = store.index_project_agent_threads("grp-1").unwrap();
        let digest = store
            .refresh_project_agent_digest("grp-1", covered, pending, Err("Offline".into()))
            .expect("digest");
        assert_eq!(digest["coverageToSequence"], 1);
        assert_eq!(digest["pendingThreadCount"], 1);
        let pin = json!({"id":"focus-manual","kind":"message","title":"Keep","pinned":true});
        store
            .conn
            .execute(
                "UPDATE project_agent_digests SET focus_items_json = ?1 WHERE project_id = 'grp-1'",
                params![json!([pin]).to_string()],
            )
            .unwrap();
        let refreshed = store
            .refresh_project_agent_digest(
                "grp-1",
                covered,
                pending,
                Ok((
                    "Generated".into(),
                    vec![
                        json!({"id":"focus-manual"}),
                        json!({"id":"fresh","title":"Review","pinned":false,"kind":"task"}),
                    ],
                )),
            )
            .unwrap();
        assert!(digest["lastGoodAt"].is_null());
        assert_eq!(refreshed["focusItems"][0], pin);
        assert_eq!(refreshed["focusItems"].as_array().unwrap().len(), 2);
        assert_eq!(refreshed["generationState"], "idle");
        assert!(refreshed["lastError"].is_null());
        let failed = store
            .refresh_project_agent_digest("grp-1", covered, pending, Err("Offline".into()))
            .unwrap();
        for field in ["summary", "focusItems", "generatedAt", "lastGoodAt"] {
            assert_eq!(failed[field], refreshed[field]);
        }
        assert_eq!(failed["lastError"], "Offline");
        assert_eq!(failed["generationState"], "failed");
        for n in 0..21 {
            store
                .upsert_project_agent_thread_index(
                    "grp-1",
                    &format!("pending-{n}"),
                    false,
                    true,
                    "pending",
                    None,
                    None,
                )
                .unwrap();
        }
        store
            .upsert_project_agent_thread_index(
                "grp-1", "excluded", true, false, "pending", None, None,
            )
            .unwrap();
        let batch = store.backfill_project_agent_thread_index("grp-1").unwrap();
        assert_eq!(batch.len(), PROJECT_AGENT_INITIAL_SUMMARY_THREAD_COUNT);
        assert!(batch.iter().all(|row| row["summaryStatus"] == "covered"
            && row["lastSummarizedAt"].is_string()
            && row["threadId"] != "excluded"));
        assert_eq!(
            store
                .backfill_project_agent_thread_index("grp-1")
                .unwrap()
                .len(),
            2
        );
        assert!(store
            .backfill_project_agent_thread_index("grp-1")
            .unwrap()
            .is_empty());
    }
}
