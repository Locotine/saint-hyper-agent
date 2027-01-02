//! What a server process that ended left open.

use rusqlite::{params, OptionalExtension};
use serde_json::Value;

use crate::{SqliteStore, SqliteStoreError};

/// A request the user never answered.
pub struct OpenInteraction {
    pub thread_id: String,
    pub turn_id: Option<String>,
    /// `approval` or `userInput`.
    pub kind: String,
    pub request_id: String,
    /// What an approval was for, as its card says.
    pub request_type: Option<String>,
}

/// A thread whose session or turn still counts as running.
pub struct RunningThread {
    pub thread_id: String,
    pub status: Option<String>,
    pub provider_name: Option<String>,
    pub provider_instance_id: Option<String>,
    pub runtime_mode: Option<String>,
    pub last_error: Option<String>,
    pub has_open_turn: bool,
}

/// A row that opens, moves or ends a provider task.
pub struct TaskActivity {
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub kind: String,
    pub payload: Value,
}

/// A turn that came before another one of its thread.
pub struct EarlierTurn {
    pub turn_id: String,
    /// It was stopped or failed.
    pub cut_short: bool,
    /// What started it. A turn the provider began by itself has none.
    pub prompt: Option<String>,
    /// The provider said or did something in it, so it read the prompt.
    pub answered: bool,
}

impl SqliteStore {
    pub fn open_interactions(&self) -> Result<Vec<OpenInteraction>, SqliteStoreError> {
        let mut rows = self.conn.prepare(
            "SELECT i.thread_id, i.turn_id, i.interaction_kind, i.request_id,
                    (SELECT json_extract(a.payload_json, '$.requestType')
                     FROM projection_thread_activities a
                     WHERE a.kind = 'approval.requested' AND a.thread_id = i.thread_id
                       AND json_extract(a.payload_json, '$.requestId') = i.request_id
                     LIMIT 1)
             FROM projection_pending_interactions i
             WHERE i.status IN ('pending', 'responding', 'retryable')
             ORDER BY i.created_at",
        )?;
        let rows = rows.query_map([], |row| {
            Ok(OpenInteraction {
                thread_id: row.get(0)?,
                turn_id: row.get(1)?,
                kind: row.get(2)?,
                request_id: row.get(3)?,
                request_type: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn threads_left_running(&self) -> Result<Vec<RunningThread>, SqliteStoreError> {
        let mut rows = self.conn.prepare(
            "SELECT * FROM (
                SELECT t.thread_id, s.status, s.provider_name, s.provider_instance_id,
                       COALESCE(s.runtime_mode, t.runtime_mode), s.last_error, s.active_turn_id,
                       EXISTS(SELECT 1 FROM projection_turns r
                              WHERE r.thread_id = t.thread_id AND r.state = 'running') AS open_turn
                FROM projection_threads t
                LEFT JOIN projection_thread_sessions s ON s.thread_id = t.thread_id
                WHERE t.deleted_at IS NULL)
             WHERE open_turn OR active_turn_id IS NOT NULL
                OR status IN ('running', 'starting', 'connecting')",
        )?;
        let rows = rows.query_map([], |row| {
            Ok(RunningThread {
                thread_id: row.get(0)?,
                status: row.get(1)?,
                provider_name: row.get(2)?,
                provider_instance_id: row.get(3)?,
                runtime_mode: row.get(4)?,
                last_error: row.get(5)?,
                has_open_turn: row.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn interrupt_open_turns(&self, thread_id: &str) -> Result<usize, SqliteStoreError> {
        Ok(self.conn.execute(
            "UPDATE projection_turns SET state = 'interrupted', completed_at = COALESCE(completed_at, ?2)
             WHERE thread_id = ?1 AND state = 'running'",
            params![thread_id, crate::repo::now_iso()],
        )?)
    }

    /// Puts a turn that still runs back to running. False when it was not marked as interrupted.
    pub fn reopen_interrupted_turn(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<bool, SqliteStoreError> {
        let reopened = self.conn.execute(
            "UPDATE projection_turns SET state = 'running', completed_at = NULL
             WHERE thread_id = ?1 AND turn_id = ?2 AND state = 'interrupted'",
            params![thread_id, turn_id],
        )?;
        Ok(reopened > 0)
    }

    /// Shows `turn_id` as the turn a subagent works in. A subagent that ended and goes on in the
    /// same turn starts it anew. False when the thread does not exist.
    pub fn begin_subagent_turn(
        &self,
        thread_id: &str,
        turn_id: &str,
        now: &str,
    ) -> Result<bool, SqliteStoreError> {
        let shown = self.conn.execute(
            "UPDATE projection_threads SET latest_turn_id = ?2, updated_at = ?3
             WHERE thread_id = ?1 AND deleted_at IS NULL",
            params![thread_id, turn_id, now],
        )?;
        if shown == 0 {
            return Ok(false);
        }
        self.conn.execute(
            "INSERT INTO projection_turns (thread_id, turn_id, state, requested_at, started_at, checkpoint_files_json)
             VALUES (?1, ?2, 'running', ?3, ?3, '[]')
             ON CONFLICT(thread_id, turn_id) DO UPDATE SET
               state = 'running', requested_at = excluded.requested_at,
               started_at = excluded.started_at, completed_at = NULL, assistant_message_id = NULL",
            params![thread_id, turn_id, now],
        )?;
        Ok(true)
    }

    /// What file changes and Hub listings of a thread reported, newest first.
    pub fn list_file_change_payloads(
        &self,
        thread_id: &str,
    ) -> Result<Vec<Value>, SqliteStoreError> {
        let mut rows = self.conn.prepare(
            "SELECT payload_json FROM projection_thread_activities
             WHERE thread_id = ?1 AND (kind = 'studio.outputs.captured'
                OR (kind = 'tool.completed' AND json_extract(payload_json, '$.itemType') = 'file_change'))
             ORDER BY created_at DESC, rowid DESC LIMIT 2000",
        )?;
        let rows = rows.query_map([thread_id], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?).unwrap_or_default()))
            .collect()
    }

    /// The id and text of the message that started a turn, and whether the turn before it failed.
    #[allow(clippy::type_complexity)]
    pub fn turn_context(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<Option<(Option<(String, String)>, bool)>, SqliteStoreError> {
        let row = self.conn.query_row(
            "SELECT m.message_id, m.text, COALESCE((SELECT p.state = 'error' FROM projection_turns p
                WHERE p.thread_id = t.thread_id AND p.turn_id IS NOT NULL AND p.row_id < t.row_id
                ORDER BY p.row_id DESC LIMIT 1), 0)
             FROM projection_turns t
             LEFT JOIN projection_thread_messages m ON m.message_id = t.pending_message_id
             WHERE t.thread_id = ?1 AND t.turn_id = ?2",
            params![thread_id, turn_id],
            |row| {
                let id: Option<String> = row.get(0)?;
                Ok((id.zip(row.get(1)?), row.get(2)?))
            },
        );
        Ok(row.optional()?)
    }

    /// The turns before `turn_id`, newest first.
    pub fn turns_before(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<Vec<EarlierTurn>, SqliteStoreError> {
        let mut rows = self.conn.prepare(
            "SELECT p.turn_id, p.state IN ('interrupted', 'error'), m.text,
                    p.state = 'completed'
                    OR EXISTS (SELECT 1 FROM projection_thread_messages said
                      WHERE said.thread_id = ?1 AND said.turn_id = p.turn_id
                        AND said.role = 'assistant')
                    OR EXISTS (SELECT 1 FROM projection_thread_activities did
                      WHERE did.thread_id = ?1 AND did.turn_id = p.turn_id
                        AND did.kind LIKE 'tool.%')
             FROM projection_turns p
             LEFT JOIN projection_thread_messages m ON m.message_id = p.pending_message_id
             WHERE p.thread_id = ?1 AND p.turn_id IS NOT NULL
               AND p.row_id < (SELECT t.row_id FROM projection_turns t
                 WHERE t.thread_id = ?1 AND t.turn_id = ?2)
             ORDER BY p.row_id DESC LIMIT 50",
        )?;
        let rows = rows.query_map([thread_id, turn_id], |row| {
            Ok(EarlierTurn {
                turn_id: row.get(0)?,
                cut_short: row.get(1)?,
                prompt: row.get(2)?,
                answered: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The tool rows of a turn, as kind and payload, oldest first.
    pub fn tool_rows(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<Vec<(String, Value)>, SqliteStoreError> {
        let mut rows = self.conn.prepare(
            "SELECT kind, payload_json FROM projection_thread_activities
             WHERE thread_id = ?1 AND turn_id = ?2
               AND kind IN ('tool.started', 'tool.updated', 'tool.completed')
             ORDER BY sequence IS NOT NULL, sequence, created_at, rowid",
        )?;
        let rows = rows.query_map([thread_id, turn_id], |row| {
            let payload: String = row.get(1)?;
            Ok((row.get(0)?, serde_json::from_str(&payload).unwrap_or_default()))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Completes the handoffs that earlier servers saved without a time and a status. The app
    /// cannot read such a thread, nor any list with it.
    pub fn complete_handoffs(&self) -> Result<usize, SqliteStoreError> {
        let threads = self.conn.execute(
            "UPDATE projection_threads
             SET handoff_json = json_set(handoff_json, '$.importedAt', created_at,
                                         '$.bootstrapStatus', 'pending')
             WHERE json_valid(handoff_json) AND json_type(handoff_json) = 'object'
               AND json_extract(handoff_json, '$.importedAt') IS NULL",
            [],
        )?;
        self.conn.execute(
            "UPDATE orchestration_events
             SET payload_json = json_set(payload_json, '$.handoff.importedAt', occurred_at,
                                         '$.handoff.bootstrapStatus', 'pending')
             WHERE event_type = 'thread.created'
               AND json_type(payload_json, '$.handoff') = 'object'
               AND json_extract(payload_json, '$.handoff.importedAt') IS NULL",
            [],
        )?;
        Ok(threads)
    }

    /// Gives a message that seems younger than the turn it started the time of that turn. Earlier
    /// servers took the time from the sender, whose clock could be ahead.
    pub fn put_messages_before_their_turns(&self) -> Result<usize, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE projection_thread_messages AS m
             SET created_at = began.at, updated_at = began.at
             FROM (SELECT t.thread_id, t.pending_message_id, MIN(a.created_at) AS at
                   FROM projection_thread_activities a
                   JOIN projection_turns t ON t.thread_id = a.thread_id AND t.turn_id = a.turn_id
                   WHERE a.kind = 'turn.started' AND t.pending_message_id IS NOT NULL
                   GROUP BY t.thread_id, t.pending_message_id) AS began
             WHERE m.thread_id = began.thread_id AND m.message_id = began.pending_message_id
               AND m.role = 'user' AND m.created_at > began.at",
            [],
        )?;
        self.conn.execute(
            "UPDATE projection_turns AS t SET requested_at = began.at, started_at = began.at
             FROM (SELECT thread_id, turn_id, MIN(created_at) AS at FROM projection_thread_activities
                   WHERE kind = 'turn.started' GROUP BY thread_id, turn_id) AS began
             WHERE t.thread_id = began.thread_id AND t.turn_id = began.turn_id
               AND t.started_at > began.at",
            [],
        )?;
        Ok(changed)
    }

    /// The live threads that sleep, and until when.
    pub fn snoozed_threads(&self) -> Result<Vec<(String, String)>, SqliteStoreError> {
        let mut rows = self.conn.prepare(
            "SELECT thread_id, snoozed_until FROM projection_threads
             WHERE snoozed_until IS NOT NULL AND archived_at IS NULL AND deleted_at IS NULL",
        )?;
        let rows = rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The tool call that launched a Claude subagent of the thread, by the subagent's task id.
    /// Later runs of it were started by other calls.
    pub fn launching_call(
        &self,
        thread_id: &str,
        task_id: &str,
    ) -> Result<Option<String>, SqliteStoreError> {
        let call = self.conn.query_row(
            "SELECT json_extract(payload_json, '$.toolUseId') AS call
             FROM projection_thread_activities
             WHERE thread_id IN (SELECT ?1 UNION
                    SELECT thread_id FROM projection_threads WHERE parent_thread_id = ?1)
                AND kind = 'task.started'
                AND json_extract(payload_json, '$.taskId') = ?2
                AND call NOT LIKE 'task:%'
             ORDER BY sequence IS NOT NULL, sequence, created_at, rowid LIMIT 1",
            params![thread_id, task_id],
            |row| row.get(0),
        );
        Ok(call.optional()?)
    }

    /// Oldest first within each thread.
    pub fn task_activities(&self) -> Result<Vec<TaskActivity>, SqliteStoreError> {
        let mut rows = self.conn.prepare(
            "SELECT a.thread_id, a.turn_id, a.kind, a.payload_json
             FROM projection_thread_activities a
             JOIN projection_threads t ON t.thread_id = a.thread_id AND t.deleted_at IS NULL
             WHERE a.kind IN ('task.started', 'task.updated', 'task.completed')
                OR (a.kind = 'runtime.warning'
                    AND json_extract(a.payload_json, '$.nativeEventType') = 'background_tasks_changed')
             ORDER BY a.thread_id, a.sequence IS NOT NULL, a.sequence, a.created_at, a.rowid",
        )?;
        let rows = rows.query_map([], |row| {
            let payload: String = row.get(3)?;
            Ok(TaskActivity {
                thread_id: row.get(0)?,
                turn_id: row.get(1)?,
                kind: row.get(2)?,
                payload: serde_json::from_str(&payload).unwrap_or_default(),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}
