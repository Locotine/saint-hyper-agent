//! SQLite repository for agent gateway thread-creation operations (TypeScript
//! `AgentGatewayOperationRepository`): the durable, exactly-once record of one caller turn's
//! creation plan, its dispatch state, and the replayable result.

use rusqlite::{params, OptionalExtension, Row};

use crate::{SqliteStore, SqliteStoreError};

/// One row of `agent_gateway_operations`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayOperationRow {
    pub operation_id: String,
    pub caller_thread_id: String,
    pub caller_turn_id: String,
    pub operation_kind: String,
    pub request_id: String,
    pub fingerprint: String,
    pub requested_count: i64,
    pub plan_json: String,
    pub status: String,
    pub result_json: Option<String>,
    pub error_json: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// What reserving a creation plan found (TypeScript `ReserveAgentGatewayOperationResult`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayReservation {
    Reserved,
    Replay,
    IdempotencyConflict,
    CreationPlanLocked,
}

/// A new reservation for one caller turn.
#[derive(Debug, Clone)]
pub struct NewGatewayOperation<'a> {
    pub operation_id: &'a str,
    pub caller_thread_id: &'a str,
    pub caller_turn_id: &'a str,
    pub request_id: &'a str,
    pub fingerprint: &'a str,
    pub requested_count: i64,
    pub plan_json: &'a str,
    pub now: &'a str,
}

const COLUMNS: &str = "operation_id, caller_thread_id, caller_turn_id, operation_kind, request_id,
    fingerprint, requested_count, plan_json, status, result_json, error_json, created_at,
    updated_at";

fn read_row(row: &Row<'_>) -> rusqlite::Result<GatewayOperationRow> {
    Ok(GatewayOperationRow {
        operation_id: row.get(0)?,
        caller_thread_id: row.get(1)?,
        caller_turn_id: row.get(2)?,
        operation_kind: row.get(3)?,
        request_id: row.get(4)?,
        fingerprint: row.get(5)?,
        requested_count: row.get(6)?,
        plan_json: row.get(7)?,
        status: row.get(8)?,
        result_json: row.get(9)?,
        error_json: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

impl SqliteStore {
    /// The create-threads operation of one caller turn (TypeScript `getByScope`).
    pub fn gateway_operation_by_scope(
        &self,
        caller_thread_id: &str,
        caller_turn_id: &str,
    ) -> Result<Option<GatewayOperationRow>, SqliteStoreError> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM agent_gateway_operations
                     WHERE caller_thread_id = ?1 AND caller_turn_id = ?2
                       AND operation_kind = 'create_threads'
                     LIMIT 1"
                ),
                params![caller_thread_id, caller_turn_id],
                read_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// TypeScript `getById`.
    pub fn gateway_operation_by_id(
        &self,
        operation_id: &str,
    ) -> Result<Option<GatewayOperationRow>, SqliteStoreError> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM agent_gateway_operations WHERE operation_id = ?1 LIMIT 1"
                ),
                params![operation_id],
                read_row,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Operations a restart interrupted, oldest first (TypeScript `listNonTerminal`).
    pub fn list_non_terminal_gateway_operations(
        &self,
    ) -> Result<Vec<GatewayOperationRow>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM agent_gateway_operations
             WHERE status IN ('reserved', 'dispatching', 'compensating')
             ORDER BY created_at ASC, operation_id ASC"
        ))?;
        let rows = stmt.query_map([], read_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// TypeScript `reserve`: inserts the plan unless the caller turn already holds one, and
    /// says how the stored plan relates to this request.
    pub fn reserve_gateway_operation(
        &self,
        input: &NewGatewayOperation<'_>,
    ) -> Result<(GatewayReservation, GatewayOperationRow), SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let inserted = tx.execute(
            "INSERT INTO agent_gateway_operations (
                operation_id, caller_thread_id, caller_turn_id, operation_kind, request_id,
                fingerprint, requested_count, plan_json, status, result_json, error_json,
                created_at, updated_at
             ) VALUES (?1, ?2, ?3, 'create_threads', ?4, ?5, ?6, ?7, 'reserved', NULL, NULL, ?8, ?8)
             ON CONFLICT (caller_thread_id, caller_turn_id, operation_kind) DO NOTHING",
            params![
                input.operation_id,
                input.caller_thread_id,
                input.caller_turn_id,
                input.request_id,
                input.fingerprint,
                input.requested_count,
                input.plan_json,
                input.now,
            ],
        )?;
        let operation = tx.query_row(
            &format!(
                "SELECT {COLUMNS} FROM agent_gateway_operations
                 WHERE caller_thread_id = ?1 AND caller_turn_id = ?2
                   AND operation_kind = 'create_threads'
                 LIMIT 1"
            ),
            params![input.caller_thread_id, input.caller_turn_id],
            read_row,
        )?;
        tx.commit()?;
        let kind = if inserted > 0 {
            GatewayReservation::Reserved
        } else if operation.request_id == input.request_id {
            if operation.fingerprint == input.fingerprint {
                GatewayReservation::Replay
            } else {
                GatewayReservation::IdempotencyConflict
            }
        } else {
            GatewayReservation::CreationPlanLocked
        };
        Ok((kind, operation))
    }

    /// TypeScript `markDispatching`: claims a reserved plan. False when another request won.
    pub fn mark_gateway_operation_dispatching(
        &self,
        operation_id: &str,
        now: &str,
    ) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE agent_gateway_operations SET status = 'dispatching', updated_at = ?2
             WHERE operation_id = ?1 AND status = 'reserved'",
            params![operation_id, now],
        )?;
        Ok(changed > 0)
    }

    /// The compare-and-set half of TypeScript `recordWorktreeCreated`: stores `new_plan` only
    /// while the operation is still dispatching with `old_plan`.
    pub fn replace_dispatching_gateway_plan(
        &self,
        operation_id: &str,
        old_plan: &str,
        new_plan: &str,
        now: &str,
    ) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE agent_gateway_operations SET plan_json = ?3, updated_at = ?4
             WHERE operation_id = ?1 AND status = 'dispatching' AND plan_json = ?2",
            params![operation_id, old_plan, new_plan, now],
        )?;
        Ok(changed > 0)
    }

    /// TypeScript `complete`: stores the replayable result, queues completion delivery for the
    /// children that asked for it, and drops the row when its caller was purged meanwhile.
    pub fn complete_gateway_operation(
        &self,
        operation_id: &str,
        result_json: &str,
        now: &str,
    ) -> Result<(), SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE agent_gateway_operations
             SET status = 'completed', result_json = ?2, error_json = NULL, updated_at = ?3
             WHERE operation_id = ?1",
            params![operation_id, result_json, now],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO agent_gateway_completions
               (child_thread_id, creator_thread_id, initial_message_id, created_at)
             SELECT json_extract(entry.value, '$.ids.threadId'), op.caller_thread_id,
               json_extract(entry.value, '$.ids.messageId'), op.created_at
             FROM agent_gateway_operations AS op, json_each(op.plan_json) AS entry
             WHERE op.operation_id = ?1
               AND json_extract(entry.value, '$.notifyCreatorOnComplete') = 1",
            params![operation_id],
        )?;
        tx.execute(
            "DELETE FROM agent_gateway_operations
             WHERE operation_id = ?1 AND caller_purged_at IS NOT NULL",
            params![operation_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// TypeScript `markCompensating`.
    pub fn mark_gateway_operation_compensating(
        &self,
        operation_id: &str,
        now: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE agent_gateway_operations SET status = 'compensating', updated_at = ?2
             WHERE operation_id = ?1 AND status IN ('reserved', 'dispatching', 'compensating')",
            params![operation_id, now],
        )?;
        Ok(())
    }

    /// TypeScript `recordCompensationFailure`: a purged caller keeps only a sanitized code.
    pub fn record_gateway_compensation_failure(
        &self,
        operation_id: &str,
        error_json: &str,
        now: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE agent_gateway_operations
             SET status = 'compensating',
                 error_json = CASE
                   WHEN caller_purged_at IS NULL THEN ?2
                   ELSE '{\"code\":\"cleanup_pending\"}'
                 END,
                 updated_at = ?3
             WHERE operation_id = ?1 AND status IN ('dispatching', 'compensating')",
            params![operation_id, error_json, now],
        )?;
        Ok(())
    }

    /// TypeScript `fail`.
    pub fn fail_gateway_operation(
        &self,
        operation_id: &str,
        error_json: &str,
        now: &str,
    ) -> Result<(), SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE agent_gateway_operations SET status = 'failed', error_json = ?2, updated_at = ?3
             WHERE operation_id = ?1",
            params![operation_id, error_json, now],
        )?;
        tx.execute(
            "DELETE FROM agent_gateway_operations
             WHERE operation_id = ?1 AND caller_purged_at IS NOT NULL",
            params![operation_id],
        )?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> SqliteStore {
        let store = SqliteStore::open_in_memory().expect("open");
        store.run_migrations().expect("migrate");
        store
    }

    fn reservation<'a>(
        request_id: &'a str,
        fingerprint: &'a str,
        plan: &'a str,
    ) -> NewGatewayOperation<'a> {
        NewGatewayOperation {
            operation_id: "op-1",
            caller_thread_id: "caller",
            caller_turn_id: "turn-1",
            request_id,
            fingerprint,
            requested_count: 1,
            plan_json: plan,
            now: "2026-01-01T00:00:00.000Z",
        }
    }

    #[test]
    fn a_caller_turn_holds_one_plan_and_replays_it() {
        let store = store();
        let plan =
            r#"[{"ids":{"messageId":"m-1","threadId":"t-1"},"notifyCreatorOnComplete":true}]"#;
        let (kind, row) = store
            .reserve_gateway_operation(&reservation("r", "f", plan))
            .unwrap();
        assert_eq!(kind, GatewayReservation::Reserved);
        assert_eq!(row.status, "reserved");
        let (kind, _) = store
            .reserve_gateway_operation(&reservation("r", "f", plan))
            .unwrap();
        assert_eq!(kind, GatewayReservation::Replay);
        let (kind, _) = store
            .reserve_gateway_operation(&reservation("r", "other", plan))
            .unwrap();
        assert_eq!(kind, GatewayReservation::IdempotencyConflict);
        let (kind, _) = store
            .reserve_gateway_operation(&reservation("r2", "f", plan))
            .unwrap();
        assert_eq!(kind, GatewayReservation::CreationPlanLocked);

        assert!(store
            .mark_gateway_operation_dispatching("op-1", "n")
            .unwrap());
        assert!(!store
            .mark_gateway_operation_dispatching("op-1", "n")
            .unwrap());
        assert!(!store
            .replace_dispatching_gateway_plan("op-1", "stale", "[]", "n")
            .unwrap());
        assert_eq!(
            store.list_non_terminal_gateway_operations().unwrap().len(),
            1
        );

        store
            .complete_gateway_operation("op-1", r#"{"ok":1}"#, "n2")
            .unwrap();
        let row = store.gateway_operation_by_id("op-1").unwrap().unwrap();
        assert_eq!(row.status, "completed");
        assert_eq!(row.result_json.as_deref(), Some(r#"{"ok":1}"#));
        let (creator, message): (String, String) = store
            .conn
            .query_row(
                "SELECT creator_thread_id, initial_message_id FROM agent_gateway_completions
                 WHERE child_thread_id = 't-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((creator.as_str(), message.as_str()), ("caller", "m-1"));
        assert!(store
            .list_non_terminal_gateway_operations()
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .gateway_operation_by_scope("caller", "turn-1")
                .unwrap()
                .map(|r| r.operation_id),
            Some("op-1".to_string())
        );
    }

    #[test]
    fn compensation_failure_hides_details_of_a_purged_caller() {
        let store = store();
        store
            .reserve_gateway_operation(&reservation("r", "f", "[]"))
            .unwrap();
        store
            .mark_gateway_operation_dispatching("op-1", "n")
            .unwrap();
        store
            .record_gateway_compensation_failure("op-1", r#"{"code":"x"}"#, "n")
            .unwrap();
        let row = store.gateway_operation_by_id("op-1").unwrap().unwrap();
        assert_eq!(row.status, "compensating");
        assert_eq!(row.error_json.as_deref(), Some(r#"{"code":"x"}"#));
        store
            .conn
            .execute(
                "UPDATE agent_gateway_operations SET caller_purged_at = 'p'",
                [],
            )
            .unwrap();
        store
            .record_gateway_compensation_failure("op-1", r#"{"code":"y"}"#, "n")
            .unwrap();
        let row = store.gateway_operation_by_id("op-1").unwrap().unwrap();
        assert_eq!(
            row.error_json.as_deref(),
            Some(r#"{"code":"cleanup_pending"}"#)
        );
        store
            .fail_gateway_operation("op-1", r#"{"code":"z"}"#, "n")
            .unwrap();
        assert!(store.gateway_operation_by_id("op-1").unwrap().is_none());
    }
}
