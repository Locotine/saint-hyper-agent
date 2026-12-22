//! SQLite repository for what external MCP integrations do (TypeScript `ExternalMcpRepository`):
//! rate-limited audit rows, the exactly-once record of each task creation, and which tasks an
//! integration owns.

use rusqlite::{params, OptionalExtension, Row};
use serde_json::json;

use crate::repo_agent_gateway::GatewayOperationRow;
use crate::{SqliteStore, SqliteStoreError};

/// One tool call about to run.
#[derive(Debug, Clone)]
pub struct NewExternalAudit<'a> {
    pub audit_id: &'a str,
    pub integration_id: &'a str,
    pub tool: &'a str,
    pub request_id: Option<&'a str>,
    pub project_id: Option<&'a str>,
    pub runtime_mode: Option<&'a str>,
    pub environment: Option<&'a str>,
    pub now: &'a str,
    /// The minute this call counts toward.
    pub window_id: i64,
    pub rate_limit_audit_id: &'a str,
    /// Older audit rows of this integration are dropped.
    pub retention_cutoff: &'a str,
    pub rate_limit_per_minute: i64,
}

/// A new task-creation reservation.
#[derive(Debug, Clone)]
pub struct NewExternalOperation<'a> {
    pub operation_id: &'a str,
    pub integration_id: &'a str,
    pub request_id: &'a str,
    pub fingerprint: &'a str,
    pub plan_json: &'a str,
    pub now: &'a str,
}

/// What reserving a task creation found (TypeScript `ReserveExternalMcpOperationResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalReservation {
    Reserved(GatewayOperationRow),
    Replay(GatewayOperationRow),
    IdempotencyConflict(GatewayOperationRow),
    ConcurrencyLimited { active: i64, limit: i64 },
    IntegrationInactive,
}

/// How committing a creation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalCompletion {
    Completed,
    /// Revoked or expired meanwhile: the operation now waits for its cleanup.
    IntegrationInactive,
    NotDispatching,
}

const ACTIVE: &str = "revoked_at IS NULL AND expires_at > ?2";
const COLUMNS: &str = "operation_id, integration_id, request_id, fingerprint, requested_count,
    plan_json, status, result_json, error_json, created_at, updated_at";

/// The shared operation row; an integration stands where a provider session's thread would.
fn read_row(row: &Row<'_>) -> rusqlite::Result<GatewayOperationRow> {
    Ok(GatewayOperationRow {
        operation_id: row.get(0)?,
        caller_thread_id: row.get(1)?,
        caller_turn_id: String::new(),
        operation_kind: "create_threads".to_string(),
        request_id: row.get(2)?,
        fingerprint: row.get(3)?,
        requested_count: row.get(4)?,
        plan_json: row.get(5)?,
        status: row.get(6)?,
        result_json: row.get(7)?,
        error_json: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

impl SqliteStore {
    /// TypeScript `assertActive`: paired, not revoked and not expired.
    pub fn external_mcp_integration_active(
        &self,
        integration_id: &str,
        now: &str,
    ) -> Result<bool, SqliteStoreError> {
        self.conn
            .query_row(
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM external_mcp_integrations
                     WHERE integration_id = ?1 AND credential_hash IS NOT NULL AND {ACTIVE}
                       AND audience = 'saint.external-mcp')"
                ),
                params![integration_id, now],
                |r| r.get(0),
            )
            .map_err(Into::into)
    }

    /// TypeScript `beginAudit`: counts the call and records it. `Ok(None)` means the
    /// integration is inactive, `Some(false)` that its minute is used up.
    pub fn begin_external_mcp_audit(
        &self,
        input: &NewExternalAudit<'_>,
    ) -> Result<Option<bool>, SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        if !self.external_mcp_integration_active(input.integration_id, input.now)? {
            return Ok(None);
        }
        tx.execute(
            "DELETE FROM external_mcp_audit_log WHERE integration_id = ?1 AND created_at < ?2",
            params![input.integration_id, input.retention_cutoff],
        )?;
        let (admitted_count, rejected_count) = tx
            .query_row(
                "SELECT admitted_count, rejected_count FROM external_mcp_rate_windows
                 WHERE integration_id = ?1 AND window_id = ?2",
                params![input.integration_id, input.window_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?
            .unwrap_or_default();
        let admitted = admitted_count < input.rate_limit_per_minute;
        tx.execute(
            "INSERT INTO external_mcp_rate_windows (
                integration_id, window_id, admitted_count, rejected_count, rejection_audit_id,
                updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (integration_id) DO UPDATE SET
                window_id = excluded.window_id,
                admitted_count = excluded.admitted_count,
                rejected_count = excluded.rejected_count,
                rejection_audit_id = excluded.rejection_audit_id,
                updated_at = excluded.updated_at",
            params![
                input.integration_id,
                input.window_id,
                admitted_count + i64::from(admitted),
                rejected_count + i64::from(!admitted),
                (!admitted).then_some(input.rate_limit_audit_id),
                input.now,
            ],
        )?;
        if admitted {
            tx.execute(
                "INSERT INTO external_mcp_audit_log (
                    audit_id, integration_id, tool, request_id, project_id, runtime_mode,
                    environment, outcome, created_task_ids_json, detail, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'started', '[]', NULL, ?8)",
                params![
                    input.audit_id,
                    input.integration_id,
                    input.tool,
                    input.request_id,
                    input.project_id,
                    input.runtime_mode,
                    input.environment,
                    input.now,
                ],
            )?;
        } else {
            tx.execute(
                "INSERT INTO external_mcp_audit_log (
                    audit_id, integration_id, tool, request_id, project_id, runtime_mode,
                    environment, outcome, created_task_ids_json, detail, created_at
                 ) VALUES (?1, ?2, ?3, NULL, NULL, NULL, NULL, 'rate_limited', '[]', ?4, ?5)
                 ON CONFLICT (audit_id) DO UPDATE SET detail = excluded.detail",
                params![
                    input.rate_limit_audit_id,
                    input.integration_id,
                    input.tool,
                    format!("Rejected {} calls in this window.", rejected_count + 1),
                    input.now,
                ],
            )?;
        }
        tx.commit()?;
        Ok(Some(admitted))
    }

    /// TypeScript `finishAudit`.
    pub fn finish_external_mcp_audit(
        &self,
        audit_id: &str,
        outcome: &str,
        created_task_ids: &[String],
        detail: Option<&str>,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE external_mcp_audit_log
             SET outcome = ?2, created_task_ids_json = ?3, detail = ?4
             WHERE audit_id = ?1",
            params![
                audit_id,
                outcome,
                json!(created_task_ids).to_string(),
                detail
            ],
        )?;
        Ok(())
    }

    fn external_operation_where(
        &self,
        condition: &str,
        values: impl rusqlite::Params,
    ) -> Result<Option<GatewayOperationRow>, SqliteStoreError> {
        self.conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM external_mcp_operations WHERE {condition} LIMIT 1"),
                values,
                read_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// TypeScript `getOperationByRequest`.
    pub fn external_mcp_operation_by_request(
        &self,
        integration_id: &str,
        request_id: &str,
    ) -> Result<Option<GatewayOperationRow>, SqliteStoreError> {
        self.external_operation_where(
            "integration_id = ?1 AND request_id = ?2",
            params![integration_id, request_id],
        )
    }

    /// TypeScript `getOperationById`.
    pub fn external_mcp_operation_by_id(
        &self,
        operation_id: &str,
    ) -> Result<Option<GatewayOperationRow>, SqliteStoreError> {
        self.external_operation_where("operation_id = ?1", params![operation_id])
    }

    /// TypeScript `listNonTerminalOperations`.
    pub fn list_non_terminal_external_mcp_operations(
        &self,
    ) -> Result<Vec<GatewayOperationRow>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM external_mcp_operations
             WHERE status IN ('reserved', 'dispatching', 'compensating')
             ORDER BY created_at ASC, operation_id ASC"
        ))?;
        let rows = stmt.query_map([], read_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// TypeScript `reserveOperation`: one plan per request id, and no more running tasks than
    /// the integration's limit.
    pub fn reserve_external_mcp_operation(
        &self,
        input: &NewExternalOperation<'_>,
    ) -> Result<ExternalReservation, SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let capacity: Option<(i64, i64)> = tx
            .query_row(
                &format!(
                    "SELECT (SELECT COUNT(*) FROM external_mcp_active_capacity_claims AS claims
                             WHERE claims.integration_id = integrations.integration_id),
                            integrations.concurrency_limit
                     FROM external_mcp_integrations AS integrations
                     WHERE integrations.integration_id = ?1 AND {ACTIVE}"
                ),
                params![input.integration_id, input.now],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((active, limit)) = capacity else {
            return Ok(ExternalReservation::IntegrationInactive);
        };
        if let Some(operation) =
            self.external_mcp_operation_by_request(input.integration_id, input.request_id)?
        {
            return Ok(if operation.fingerprint == input.fingerprint {
                ExternalReservation::Replay(operation)
            } else {
                ExternalReservation::IdempotencyConflict(operation)
            });
        }
        if active >= limit {
            return Ok(ExternalReservation::ConcurrencyLimited { active, limit });
        }
        tx.execute(
            "INSERT INTO external_mcp_operations (
                operation_id, integration_id, request_id, fingerprint, requested_count, plan_json,
                status, result_json, error_json, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, 1, ?5, 'reserved', NULL, NULL, ?6, ?6)",
            params![
                input.operation_id,
                input.integration_id,
                input.request_id,
                input.fingerprint,
                input.plan_json,
                input.now,
            ],
        )?;
        let operation = self
            .external_mcp_operation_by_id(input.operation_id)?
            .ok_or(SqliteStoreError::Sqlite(
                rusqlite::Error::QueryReturnedNoRows,
            ))?;
        tx.commit()?;
        Ok(ExternalReservation::Reserved(operation))
    }

    /// TypeScript `markOperationDispatching`.
    pub fn mark_external_mcp_operation_dispatching(
        &self,
        operation_id: &str,
        now: &str,
    ) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE external_mcp_operations SET status = 'dispatching', updated_at = ?2
             WHERE operation_id = ?1 AND status = 'reserved'",
            params![operation_id, now],
        )?;
        Ok(changed > 0)
    }

    /// The compare-and-set half of TypeScript `recordOperationWorktreeCreated`.
    pub fn replace_dispatching_external_mcp_plan(
        &self,
        operation_id: &str,
        old_plan: &str,
        new_plan: &str,
        now: &str,
    ) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE external_mcp_operations SET plan_json = ?3, updated_at = ?4
             WHERE operation_id = ?1 AND status = 'dispatching' AND plan_json = ?2",
            params![operation_id, old_plan, new_plan, now],
        )?;
        Ok(changed > 0)
    }

    /// TypeScript `markOperationCompensating` and, with an error,
    /// `recordOperationCompensationFailure`.
    pub fn mark_external_mcp_operation_compensating(
        &self,
        operation_id: &str,
        error_json: Option<&str>,
        now: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE external_mcp_operations
             SET status = 'compensating', error_json = COALESCE(?2, error_json), updated_at = ?3
             WHERE operation_id = ?1",
            params![operation_id, error_json, now],
        )?;
        Ok(())
    }

    /// TypeScript `completeOperation`: a revoked or expired integration commits nothing, so
    /// the caller still cleans up what it created.
    pub fn complete_external_mcp_operation(
        &self,
        operation_id: &str,
        result_json: &str,
        now: &str,
    ) -> Result<ExternalCompletion, SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let operation = self.external_mcp_operation_by_id(operation_id)?;
        let Some(operation) = operation.filter(|op| op.status == "dispatching") else {
            return Ok(ExternalCompletion::NotDispatching);
        };
        let outcome = if self.external_mcp_integration_active(&operation.caller_thread_id, now)? {
            tx.execute(
                "UPDATE external_mcp_operations
                 SET status = 'completed', result_json = ?2, error_json = NULL, updated_at = ?3
                 WHERE operation_id = ?1",
                params![operation_id, result_json, now],
            )?;
            ExternalCompletion::Completed
        } else {
            let error = json!({
                "code": "integration_inactive_before_commit",
                "message": "External MCP integration became inactive before creation committed.",
            });
            self.mark_external_mcp_operation_compensating(
                operation_id,
                Some(&error.to_string()),
                now,
            )?;
            ExternalCompletion::IntegrationInactive
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// TypeScript `failOperationAndTask`: ends the operation and the task it planned.
    pub fn fail_external_mcp_operation(
        &self,
        operation_id: &str,
        error_json: &str,
        now: &str,
    ) -> Result<(), SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        self.mark_external_mcp_task(operation_id, "failed", now)?;
        tx.execute(
            "UPDATE external_mcp_operations
             SET status = 'failed', error_json = ?2, updated_at = ?3
             WHERE operation_id = ?1",
            params![operation_id, error_json, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// TypeScript `registerTask`: the integration owns this thread from here on.
    pub fn register_external_mcp_task(
        &self,
        operation: &GatewayOperationRow,
        thread_id: &str,
        project_id: &str,
        now: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO external_mcp_tasks (
                integration_id, operation_id, request_id, thread_id, project_id, status,
                created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'planned', ?6, ?6)
             ON CONFLICT (integration_id, thread_id) DO NOTHING",
            params![
                operation.caller_thread_id,
                operation.operation_id,
                operation.request_id,
                thread_id,
                project_id,
                now,
            ],
        )?;
        Ok(())
    }

    /// TypeScript `markTaskStatus`.
    pub fn mark_external_mcp_task(
        &self,
        operation_id: &str,
        status: &str,
        now: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE external_mcp_tasks SET status = ?2, updated_at = ?3 WHERE operation_id = ?1",
            params![operation_id, status, now],
        )?;
        Ok(())
    }

    /// Whether the integration created this thread (TypeScript `getTask`).
    pub fn external_mcp_task_exists(
        &self,
        integration_id: &str,
        thread_id: &str,
    ) -> Result<bool, SqliteStoreError> {
        self.conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM external_mcp_tasks
                 WHERE integration_id = ?1 AND thread_id = ?2)",
                params![integration_id, thread_id],
                |r| r.get(0),
            )
            .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "2026-01-01T00:00:00.000Z";
    const LATER: &str = "2099-01-01T00:00:00.000Z";

    fn store() -> SqliteStore {
        let store = SqliteStore::open_in_memory().unwrap();
        store.run_migrations().unwrap();
        store
            .create_external_mcp_integration(
                "i",
                "Test",
                "other",
                &[],
                "all",
                &[],
                LATER,
                "code",
                LATER,
                2,
                1,
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE external_mcp_integrations SET credential_hash = 'h'",
                [],
            )
            .unwrap();
        store
    }

    fn audit<'a>(id: &'a str, window_id: i64) -> NewExternalAudit<'a> {
        NewExternalAudit {
            audit_id: id,
            integration_id: "i",
            tool: "saint_overview",
            request_id: None,
            project_id: None,
            runtime_mode: None,
            environment: None,
            now: NOW,
            window_id,
            rate_limit_audit_id: "rate",
            retention_cutoff: "2025-01-01T00:00:00.000Z",
            rate_limit_per_minute: 2,
        }
    }

    fn reserve(store: &SqliteStore, request: &str, fingerprint: &str) -> ExternalReservation {
        store
            .reserve_external_mcp_operation(&NewExternalOperation {
                operation_id: &format!("op-{request}"),
                integration_id: "i",
                request_id: request,
                fingerprint,
                plan_json: "[]",
                now: NOW,
            })
            .unwrap()
    }

    #[test]
    fn calls_are_counted_per_minute_and_audited() {
        let store = store();
        let begin = |id: &str, window| store.begin_external_mcp_audit(&audit(id, window)).unwrap();
        assert_eq!(begin("a", 1), Some(true));
        assert_eq!(begin("b", 1), Some(true));
        assert_eq!(begin("c", 1), Some(false));
        assert_eq!(begin("d", 1), Some(false));
        assert_eq!(begin("e", 2), Some(true));
        store
            .finish_external_mcp_audit("a", "success", &["t".into()], None)
            .unwrap();
        let row = |id: &str| -> (String, String, Option<String>) {
            store
                .conn
                .query_row(
                    "SELECT outcome, created_task_ids_json, detail FROM external_mcp_audit_log
                     WHERE audit_id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap()
        };
        assert_eq!(row("a"), ("success".into(), r#"["t"]"#.into(), None));
        assert_eq!(row("rate").0, "rate_limited");
        assert_eq!(
            row("rate").2.as_deref(),
            Some("Rejected 2 calls in this window.")
        );
        store.revoke_external_mcp_integration("i").unwrap();
        assert_eq!(begin("f", 3), None);
    }

    #[test]
    fn creations_replay_respect_the_limit_and_need_an_active_integration() {
        let store = store();
        let ExternalReservation::Reserved(operation) = reserve(&store, "r1", "f") else {
            panic!("expected a reservation");
        };
        assert!(matches!(
            reserve(&store, "r1", "f"),
            ExternalReservation::Replay(_)
        ));
        assert!(matches!(
            reserve(&store, "r1", "other"),
            ExternalReservation::IdempotencyConflict(_)
        ));
        assert_eq!(
            reserve(&store, "r2", "f"),
            ExternalReservation::ConcurrencyLimited {
                active: 1,
                limit: 1
            }
        );
        let id = operation.operation_id.as_str();
        let complete = || {
            store
                .complete_external_mcp_operation(id, "{}", NOW)
                .unwrap()
        };
        assert_eq!(complete(), ExternalCompletion::NotDispatching);
        assert!(store
            .mark_external_mcp_operation_dispatching(id, NOW)
            .unwrap());
        assert!(!store
            .mark_external_mcp_operation_dispatching(id, NOW)
            .unwrap());
        store
            .register_external_mcp_task(&operation, "t", "p", NOW)
            .unwrap();
        assert!(store.external_mcp_task_exists("i", "t").unwrap());
        assert!(!store.external_mcp_task_exists("other", "t").unwrap());
        store.revoke_external_mcp_integration("i").unwrap();
        assert_eq!(complete(), ExternalCompletion::IntegrationInactive);
        assert_eq!(
            store
                .list_non_terminal_external_mcp_operations()
                .unwrap()
                .len(),
            1
        );
        store.fail_external_mcp_operation(id, "{}", NOW).unwrap();
        assert!(store
            .list_non_terminal_external_mcp_operations()
            .unwrap()
            .is_empty());
        assert_eq!(
            reserve(&store, "r2", "f"),
            ExternalReservation::IntegrationInactive
        );
    }
}
