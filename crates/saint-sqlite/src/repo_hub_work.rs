//! TypeScript `persistence/Layers/HubWorkRepository.ts`: durable Hub work items. Each item
//! keeps its full record as JSON plus the columns the queue and capacity queries read.

use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};

use crate::{SqliteStore, SqliteStoreError};

/// Why a Hub work write did not happen.
#[derive(Debug)]
pub enum HubWorkError {
    /// The stored plan or revision disagrees with the write (TypeScript code `conflict`).
    Conflict(String),
    Storage(SqliteStoreError),
}

impl From<SqliteStoreError> for HubWorkError {
    fn from(error: SqliteStoreError) -> Self {
        Self::Storage(error)
    }
}

impl From<rusqlite::Error> for HubWorkError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(error.into())
    }
}

impl std::fmt::Display for HubWorkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict(message) => f.write_str(message),
            // TypeScript `storageError` hides the cause behind one message.
            Self::Storage(_) => f.write_str("Could not persist hub work."),
        }
    }
}

/// A new submission (TypeScript `HubWorkRepositoryShape["submit"]` input).
pub struct HubWorkSubmission<'a> {
    pub project_id: &'a str,
    pub request_id: &'a str,
    pub scope_key: &'a str,
    pub fingerprint: &'a str,
    pub legacy_fingerprint: Option<&'a str>,
    pub records: Vec<Value>,
}

/// TypeScript `availableCapacity`: held slots plus untracked running workers stay under the
/// Hub's concurrent-worker limit (at most 8).
const AVAILABLE_CAPACITY: &str = "(
      (SELECT COUNT(*) FROM project_agent_work_items held
        WHERE held.project_id = queued.project_id AND held.slot_held = 1)
      + (SELECT COUNT(*) FROM (
          SELECT assigned_thread_id AS thread_id FROM project_agent_tasks
            WHERE project_id = queued.project_id AND status = 'running' AND archived_at IS NULL
              AND assigned_thread_id IS NOT NULL
          UNION
          SELECT thread_id FROM project_agent_managed_workers
            WHERE project_id = queued.project_id AND settled_at IS NULL
        ) legacy WHERE NOT EXISTS (
          SELECT 1 FROM project_agent_work_items tracked WHERE tracked.worker_thread_id = legacy.thread_id
        ))
    ) < MIN(8, COALESCE(json_extract(config.limits_json, '$.maxConcurrentWorkers'), 8))";

/// The Hub may start this item's target: its own project or a linked repository.
const TARGET_LINKED: &str = "(
      json_extract(queued.record_json, '$.targetProjectId') = queued.project_id
      OR EXISTS (SELECT 1 FROM project_agent_linked_projects linked
        WHERE linked.project_id = queued.project_id
          AND linked.linked_project_id = json_extract(queued.record_json, '$.targetProjectId'))
    )";

const HUB_ACTIVE: &str =
    "config.enabled = 1 AND config.paused_at IS NULL AND config.archived_at IS NULL";

fn decode(raw: String) -> Result<Value, SqliteStoreError> {
    serde_json::from_str(&raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
            .into()
    })
}

fn text<'a>(record: &'a Value, key: &str) -> &'a str {
    record[key].as_str().unwrap_or_default()
}

impl SqliteStore {
    fn hub_work_rows(
        &self,
        sql: &str,
        args: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(args, |row| row.get::<_, String>(0))?;
        rows.map(|raw| decode(raw?)).collect()
    }

    fn hub_work_row(
        &self,
        sql: &str,
        args: &[&dyn rusqlite::ToSql],
    ) -> Result<Option<Value>, SqliteStoreError> {
        let raw: Option<String> = self
            .conn
            .query_row(sql, args, |row| row.get(0))
            .optional()?;
        raw.map(decode).transpose()
    }

    /// TypeScript `listByScope`.
    pub fn list_hub_work_by_scope(
        &self,
        project_id: &str,
        scope_key: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        self.hub_work_rows(
            "SELECT record_json FROM project_agent_work_items
             WHERE project_id = ?1 AND scope_key = ?2 ORDER BY task_index",
            &[&project_id, &scope_key],
        )
    }

    /// TypeScript `list`.
    pub fn list_hub_work(&self, project_id: &str) -> Result<Vec<Value>, SqliteStoreError> {
        self.hub_work_rows(
            "SELECT record_json FROM project_agent_work_items WHERE project_id = ?1 ORDER BY sequence",
            &[&project_id],
        )
    }

    /// TypeScript `get`.
    pub fn get_hub_work(&self, work_item_id: &str) -> Result<Option<Value>, SqliteStoreError> {
        self.hub_work_row(
            "SELECT record_json FROM project_agent_work_items WHERE work_item_id = ?1",
            &[&work_item_id],
        )
    }

    /// TypeScript `findByWorker`.
    pub fn find_hub_work_by_worker(
        &self,
        thread_id: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        self.hub_work_row(
            "SELECT record_json FROM project_agent_work_items WHERE worker_thread_id = ?1",
            &[&thread_id],
        )
    }

    /// TypeScript `listPendingProjects`.
    pub fn list_hub_work_pending_projects(&self) -> Result<Vec<String>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT project_id FROM project_agent_work_items
             WHERE state IN ('queued', 'starting', 'working', 'waiting', 'idle')",
        )?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// TypeScript `submit`: a request id freezes its source scope and task set; tasks already
    /// frozen under the scope keep their first decision. Returns the scope's items and whether
    /// nothing new was stored.
    pub fn submit_hub_work(
        &self,
        input: &HubWorkSubmission<'_>,
    ) -> Result<(Vec<Value>, bool), HubWorkError> {
        let tx = self.conn.unchecked_transaction()?;
        let request: Option<(String, String)> = tx
            .query_row(
                "SELECT scope_key, fingerprint FROM project_agent_work_requests
                 WHERE project_id = ?1 AND request_id = ?2",
                params![input.project_id, input.request_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((scope_key, fingerprint)) = &request {
            if scope_key != input.scope_key
                || (fingerprint != input.fingerprint
                    && Some(fingerprint.as_str()) != input.legacy_fingerprint)
            {
                return Err(HubWorkError::Conflict(
                    "This request ID already belongs to a different hub work plan.".into(),
                ));
            }
        }
        let existing = self.list_hub_work_by_scope(input.project_id, input.scope_key)?;
        let frozen_fingerprint = |record: &Value| {
            record["taskFingerprint"]
                .as_str()
                .or(record["fingerprint"].as_str())
                .map(ToString::to_string)
        };
        // Recheck the decision under the write transaction: the service's earlier scope read
        // may have raced another coordinator submission.
        for record in &input.records {
            let previous = existing.iter().find(|r| r["id"] == record["id"]);
            if text(record, "projectId") != input.project_id
                || text(record, "requestId") != input.request_id
                || text(record, "scopeKey") != input.scope_key
                || text(record, "fingerprint") != input.fingerprint
                || previous.is_some_and(|p| frozen_fingerprint(p) != frozen_fingerprint(record))
            {
                return Err(HubWorkError::Conflict(
                    "This task already belongs to a different frozen hub work plan.".into(),
                ));
            }
        }
        let fresh: Vec<&Value> = input
            .records
            .iter()
            .filter(|record| !existing.iter().any(|r| r["id"] == record["id"]))
            .collect();
        // Only the transaction can allocate an append position safely.
        let mut task_index = existing
            .iter()
            .filter_map(|r| r["taskIndex"].as_i64())
            .max()
            .unwrap_or(-1);
        for record in &fresh {
            task_index += 1;
            let mut stored = (*record).clone();
            stored["taskIndex"] = task_index.into();
            tx.execute(
                "INSERT INTO project_agent_work_items
                   (work_item_id, project_id, scope_key, task_index, state, worker_thread_id, slot_held, revision, record_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    text(&stored, "id"),
                    text(&stored, "projectId"),
                    text(&stored, "scopeKey"),
                    task_index,
                    text(&stored, "state"),
                    stored["workerThreadId"].as_str(),
                    i64::from(stored["slotHeld"] == true),
                    stored["revision"].as_i64().unwrap_or_default(),
                    stored.to_string(),
                ],
            )?;
        }
        let items = self.list_hub_work_by_scope(input.project_id, input.scope_key)?;
        tx.execute(
            "INSERT OR IGNORE INTO project_agent_work_requests (project_id, request_id, scope_key, fingerprint)
             VALUES (?1, ?2, ?3, ?4)",
            params![input.project_id, input.request_id, input.scope_key, input.fingerprint],
        )?;
        tx.commit()?;
        Ok((items, fresh.is_empty()))
    }

    /// TypeScript `claimNext`: starts the oldest queued item of an active Hub whose target is
    /// linked, while a worker slot is free. Items in `held` stay queued.
    pub fn claim_next_hub_work(
        &self,
        project_id: &str,
        now: &str,
        held: &[String],
    ) -> Result<Option<Value>, SqliteStoreError> {
        self.hub_work_row(
            &format!(
                "UPDATE project_agent_work_items
                 SET state = 'starting', slot_held = 1, revision = revision + 1,
                   record_json = json_set(record_json, '$.state', 'starting', '$.slotHeld', json('true'),
                     '$.queueReason', NULL, '$.revision', revision + 1, '$.updatedAt', ?2, '$.admittedAt', ?2)
                 WHERE work_item_id = (
                   SELECT queued.work_item_id FROM project_agent_work_items queued
                   JOIN project_agent_configs config ON config.project_id = queued.project_id
                   WHERE queued.project_id = ?1 AND queued.state = 'queued' AND {HUB_ACTIVE}
                     AND {TARGET_LINKED} AND {AVAILABLE_CAPACITY}
                     AND queued.work_item_id NOT IN (SELECT value FROM json_each(?3))
                   ORDER BY queued.sequence LIMIT 1
                 )
                 RETURNING record_json"
            ),
            &[&project_id, &now, &serde_json::json!(held).to_string()],
        )
    }

    /// TypeScript `reserveWorker`: admits a follow-up for an item's worker, keeping its slot
    /// or taking a free one, and remembers the state to restore if the follow-up fails.
    pub fn reserve_hub_worker(
        &self,
        thread_id: &str,
        command_id: &str,
        message_id: &str,
        now: &str,
    ) -> Result<Option<Value>, SqliteStoreError> {
        self.hub_work_row(
            &format!(
                "UPDATE project_agent_work_items
                 SET state = 'starting', slot_held = 1, revision = revision + 1,
                   record_json = json_set(record_json, '$.state', 'starting', '$.slotHeld', json('true'),
                     '$.queueReason', NULL, '$.revision', revision + 1, '$.updatedAt', ?4, '$.admittedAt', ?4,
                     '$.admissionCommandId', ?2, '$.admissionMessageId', ?3,
                     '$.admissionPreviousState', state,
                     '$.admissionPreviousSlotHeld', json(CASE WHEN slot_held = 1 THEN 'true' ELSE 'false' END))
                 WHERE work_item_id = (
                   SELECT queued.work_item_id FROM project_agent_work_items queued
                   JOIN project_agent_configs config ON config.project_id = queued.project_id
                   WHERE queued.worker_thread_id = ?1
                     AND (queued.state != 'starting' OR json_extract(queued.record_json, '$.admissionCommandId') IS NULL)
                     AND queued.state IN ('idle', 'completed', 'failed', 'waiting', 'working', 'starting')
                     AND {HUB_ACTIVE} AND {TARGET_LINKED}
                     AND (queued.slot_held = 1 OR {AVAILABLE_CAPACITY})
                 ) RETURNING record_json"
            ),
            &[&thread_id, &command_id, &message_id, &now],
        )
    }

    /// TypeScript `save`: one revision step at a time.
    pub fn save_hub_work(
        &self,
        record: &Value,
        expected_revision: i64,
    ) -> Result<Value, HubWorkError> {
        if record["revision"].as_i64() != Some(expected_revision + 1) {
            return Err(HubWorkError::Conflict(
                "Hub work revisions must advance once.".into(),
            ));
        }
        self.hub_work_row(
            "UPDATE project_agent_work_items
             SET state = ?2, worker_thread_id = ?3, slot_held = ?4, revision = ?5, record_json = ?6
             WHERE work_item_id = ?1 AND revision = ?7
             RETURNING record_json",
            &[
                &text(record, "id"),
                &text(record, "state"),
                &record["workerThreadId"].as_str(),
                &i64::from(record["slotHeld"] == true),
                &(expected_revision + 1),
                &record.to_string(),
                &expected_revision,
            ],
        )?
        .ok_or_else(|| HubWorkError::Conflict("Hub work changed. Reload and retry.".into()))
    }
}

/// Threads a coordinator just created, to track as its workers (TypeScript
/// `recordManagedWorkerThreads`).
pub struct ManagedWorkerBatch<'a> {
    pub project_id: &'a str,
    pub coordinator_thread_id: &'a str,
    pub request_id: &'a str,
    pub batch_id: &'a str,
    /// Thread id, title and first prompt of each worker.
    pub threads: &'a [(String, String, Option<String>)],
    pub now: &'a str,
}

/// TypeScript `ProjectAgentRepository` worker queries used when a coordinator creates workers.
impl SqliteStore {
    /// The Hubs the queue scans (TypeScript `listConfigs`, project ids only).
    pub fn list_hub_project_ids(&self) -> Result<Vec<String>, SqliteStoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT project_id FROM project_agent_configs ORDER BY created_at ASC")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// TypeScript `countRunningWorkers`: task-assigned threads plus unsettled managed workers,
    /// a thread in both counted once.
    pub fn count_project_agent_running_workers(
        &self,
        project_id: &str,
    ) -> Result<i64, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM (
                   SELECT assigned_thread_id AS thread_id FROM project_agent_tasks
                   WHERE project_id = ?1 AND status = 'running' AND archived_at IS NULL
                     AND assigned_thread_id IS NOT NULL
                   UNION
                   SELECT thread_id FROM project_agent_managed_workers
                   WHERE project_id = ?1 AND settled_at IS NULL
                 )",
                params![project_id],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    /// TypeScript `recordManagedWorkerThreads`. Every created thread is indexed and tracked as a
    /// managed worker; under an active goal each also gets a running task with its first attempt.
    /// Returns the project events to publish once the surrounding transaction commits.
    pub fn record_managed_workers(
        &self,
        batch: &ManagedWorkerBatch<'_>,
    ) -> Result<Result<Vec<Value>, String>, SqliteStoreError> {
        let project_id = batch.project_id;
        let goal = self
            .get_active_project_agent_goal(project_id)?
            .filter(|goal| goal["status"] == "active");
        let goal_id = goal
            .as_ref()
            .and_then(|goal| goal["id"].as_str())
            .map(ToString::to_string);
        let mut events = Vec::new();
        for (index, (thread_id, title, prompt)) in batch.threads.iter().enumerate() {
            let title = if title.is_empty() {
                format!("Worker {}", index + 1)
            } else {
                title.clone()
            };
            let entry = self.upsert_project_agent_thread_index(
                project_id,
                thread_id,
                false,
                false,
                "pending",
                Some(batch.now),
                None,
            )?;
            events.push(json!({
                "type": "thread-index-upserted",
                "projectId": project_id,
                "threads": [entry],
            }));
            let mut task_id = None;
            if let Some(goal_id) = &goal_id {
                let task = match self.create_project_agent_task(
                    project_id,
                    goal_id,
                    &title,
                    None,
                    None,
                    &[],
                )? {
                    Ok(task) => task,
                    Err(message) => return Ok(Err(message)),
                };
                let id = task["id"].as_str().unwrap_or_default().to_string();
                events.push(json!({ "type": "task-upserted", "task": task }));
                let created = self.append_project_agent_activity(
                    project_id,
                    "task-created",
                    "coordinator",
                    Some(batch.coordinator_thread_id),
                    Some(goal_id),
                    Some(&id),
                    None,
                    &format!("Created task: {title}"),
                )?;
                events.push(json!({ "type": "activity-appended", "activity": created }));
                self.conn.execute(
                    "UPDATE project_agent_tasks
                     SET status = 'running', assigned_thread_id = ?3, revision = revision + 1,
                       updated_at = ?4
                     WHERE project_id = ?1 AND task_id = ?2",
                    params![project_id, id, thread_id, batch.now],
                )?;
                self.conn.execute(
                    "INSERT INTO project_agent_task_attempts (
                       attempt_id, project_id, task_id, worker_thread_id, gateway_operation_id,
                       request_id, attempt_number, outcome, error, created_at, finished_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 'running', NULL, ?7, NULL)
                     ON CONFLICT (request_id) DO UPDATE SET
                       outcome = excluded.outcome, error = excluded.error,
                       finished_at = excluded.finished_at",
                    params![
                        uuid::Uuid::new_v4().to_string(),
                        project_id,
                        id,
                        thread_id,
                        batch.request_id,
                        format!("{}:attempt:{thread_id}", batch.request_id),
                        batch.now,
                    ],
                )?;
                task_id = Some(id);
            }
            self.conn.execute(
                "INSERT INTO project_agent_managed_workers (
                   project_id, thread_id, batch_id, request_id, title, task_id,
                   settled_at, settle_outcome, waiting_since, stuck_kind, stuck_since,
                   task_prompt, recovery_episode, recovery_step, nudge_at, recoveries_used,
                   needs_you, needs_you_at, active_turn_origin, active_turn_command_id,
                   result_summary, result_at, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, NULL, NULL, NULL, ?7, NULL, 0, NULL,
                   0, 0, NULL, 'coordinator', NULL, NULL, NULL, ?8, ?8)
                 ON CONFLICT (project_id, thread_id) DO UPDATE SET
                   batch_id = excluded.batch_id, request_id = excluded.request_id,
                   title = excluded.title, task_id = excluded.task_id,
                   settled_at = NULL, settle_outcome = NULL, waiting_since = NULL,
                   stuck_kind = NULL, stuck_since = NULL, task_prompt = excluded.task_prompt,
                   recovery_episode = NULL, recovery_step = 0, nudge_at = NULL,
                   recoveries_used = 0, needs_you = 0, needs_you_at = NULL,
                   active_turn_origin = 'coordinator', active_turn_command_id = NULL,
                   result_summary = NULL, result_at = NULL,
                   created_at = excluded.created_at, updated_at = excluded.updated_at",
                params![
                    project_id,
                    thread_id,
                    batch.batch_id,
                    batch.request_id,
                    title,
                    task_id,
                    prompt,
                    batch.now,
                ],
            )?;
            let opened = self.append_project_agent_activity(
                project_id,
                "task-created",
                "coordinator",
                Some(batch.coordinator_thread_id),
                goal_id.as_deref(),
                None,
                None,
                &format!("Opened worker: {title}"),
            )?;
            events.push(json!({ "type": "activity-appended", "activity": opened }));
        }
        if let Some(goal_id) = &goal_id {
            self.conn.execute(
                "UPDATE project_agent_goals
                 SET worker_creation_count = worker_creation_count + ?2, revision = revision + 1,
                   updated_at = ?3
                 WHERE goal_id = ?1",
                params![goal_id, batch.threads.len() as i64, batch.now],
            )?;
        }
        Ok(Ok(events))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> SqliteStore {
        let store = SqliteStore::open_in_memory().expect("open");
        store.run_migrations().expect("migrate");
        store
            .conn
            .execute(
                "INSERT INTO project_agent_configs (project_id, coordinator_thread_id, coordinator_name,
                   coordinator_model_selection_json, limits_json, capture_enabled, enabled, revision,
                   created_at, updated_at)
                 VALUES ('hub', 'coord', 'C', '{}', '{\"maxConcurrentWorkers\":1}', 0, 1, 0, 'n', 'n')",
                [],
            )
            .unwrap();
        store
    }

    fn record(id: &str, key: &str) -> Value {
        json!({
            "id": id, "projectId": "hub", "targetProjectId": "hub", "requestId": "r",
            "scopeKey": "s", "fingerprint": "f", "taskIndex": 0, "taskKey": key,
            "taskFingerprint": format!("tf-{key}"), "state": "queued", "workerThreadId": null,
            "slotHeld": false, "revision": 0,
        })
    }

    #[test]
    fn submissions_freeze_claims_respect_capacity_and_saves_advance_once() {
        let store = store();
        let submission = |records| HubWorkSubmission {
            project_id: "hub",
            request_id: "r",
            scope_key: "s",
            fingerprint: "f",
            legacy_fingerprint: None,
            records,
        };
        let (items, replayed) = store
            .submit_hub_work(&submission(vec![record("w-1", "a"), record("w-2", "b")]))
            .unwrap();
        assert_eq!((items.len(), replayed), (2, false));
        assert_eq!(items[1]["taskIndex"], 1);
        let (_, replayed) = store
            .submit_hub_work(&submission(vec![record("w-1", "a")]))
            .unwrap();
        assert!(replayed);
        let mut changed = record("w-1", "a");
        changed["taskFingerprint"] = json!("other");
        assert!(matches!(
            store.submit_hub_work(&submission(vec![changed])),
            Err(HubWorkError::Conflict(_))
        ));
        let mut other = submission(vec![]);
        other.fingerprint = "g";
        assert_eq!(
            store.submit_hub_work(&other).unwrap_err().to_string(),
            "This request ID already belongs to a different hub work plan."
        );

        // One slot: the first claim takes it, the second waits.
        let claimed = store
            .claim_next_hub_work("hub", "t1", &[])
            .unwrap()
            .unwrap();
        assert_eq!(claimed["id"], "w-1");
        assert_eq!(claimed["state"], "starting");
        assert_eq!(claimed["slotHeld"], true);
        assert_eq!(claimed["revision"], 1);
        assert!(store
            .claim_next_hub_work("hub", "t2", &[])
            .unwrap()
            .is_none());

        let mut working = claimed.clone();
        working["workerThreadId"] = json!("worker-1");
        working["state"] = json!("working");
        working["revision"] = json!(2);
        let saved = store.save_hub_work(&working, 1).unwrap();
        assert_eq!(saved["workerThreadId"], "worker-1");
        assert_eq!(
            store.find_hub_work_by_worker("worker-1").unwrap().unwrap()["id"],
            "w-1"
        );
        assert_eq!(
            store.save_hub_work(&working, 1).unwrap_err().to_string(),
            "Hub work changed. Reload and retry."
        );
        // A follow-up keeps the worker's own slot.
        let admitted = store
            .reserve_hub_worker("worker-1", "cmd", "m", "t4")
            .unwrap()
            .unwrap();
        assert_eq!(admitted["admissionPreviousState"], "working");
        assert_eq!(admitted["admissionPreviousSlotHeld"], true);
        assert!(store
            .reserve_hub_worker("worker-1", "cmd2", "m2", "t4")
            .unwrap()
            .is_none());
        assert_eq!(store.list_hub_work_pending_projects().unwrap(), vec!["hub"]);
        assert_eq!(store.list_hub_work("hub").unwrap().len(), 2);
    }
}
