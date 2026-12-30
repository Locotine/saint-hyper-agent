//! The messages that wait for the turn before them (TypeScript `QueuedTurnPromotions.ts`).

use rusqlite::params;
use serde_json::Value;

use crate::{repo::now_iso, SqliteStore, SqliteStoreError};

/// A message that waited when the server ended.
pub struct WaitingMessage {
    pub thread_id: String,
    pub message_id: String,
    /// The sequence and payload of its `thread.turn-queued` event.
    pub sequence: i64,
    pub queued: Value,
}

impl SqliteStore {
    /// Saves that a message waits. A message that waits again keeps one row.
    pub fn save_waiting_message(
        &self,
        sequence: i64,
        thread_id: &str,
        message_id: &str,
        dispatch_mode: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO queued_turn_promotions (queued_event_sequence, thread_id, message_id,
               dispatch_mode, state, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?5)
             ON CONFLICT DO UPDATE SET queued_event_sequence = excluded.queued_event_sequence,
               dispatch_mode = excluded.dispatch_mode, updated_at = excluded.updated_at",
            params![sequence, thread_id, message_id, dispatch_mode, now_iso()],
        )?;
        Ok(())
    }

    /// The turn of a message starts, so the message no longer waits.
    pub fn promote_waiting_message(
        &self,
        thread_id: &str,
        message_id: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE queued_turn_promotions
             SET state = 'promoted', promoted_at = ?3, updated_at = ?3
             WHERE thread_id = ?1 AND message_id = ?2 AND state IN ('queued', 'promoting')",
            params![thread_id, message_id, now_iso()],
        )?;
        Ok(())
    }

    /// The agent read a waiting message in the middle of a turn, so it starts none of its own.
    pub fn waiting_message_read(
        &self,
        thread_id: &str,
        message_id: &str,
    ) -> Result<(), SqliteStoreError> {
        self.promote_waiting_message(thread_id, message_id)?;
        self.conn.execute(
            "UPDATE projection_thread_messages SET starts_new_turn = 0
             WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id],
        )?;
        Ok(())
    }

    /// Drops one waiting message of a thread, or all of them. All of them go when the user stops
    /// the thread: `claim_owner` tells these from one that was taken out, since the chat still
    /// shows them and the next turn has to hand them over.
    pub fn cancel_waiting_messages(
        &self,
        thread_id: &str,
        message_id: Option<&str>,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE queued_turn_promotions SET state = 'cancelled', updated_at = ?3,
               claim_owner = CASE WHEN ?2 IS NULL THEN 'stopped' END
             WHERE thread_id = ?1 AND (?2 IS NULL OR message_id = ?2)
               AND state IN ('queued', 'promoting')",
            params![thread_id, message_id, now_iso()],
        )?;
        Ok(())
    }

    /// Ends the wait of one message that could not be sent, for the next turn to hand over like
    /// those of a stopped thread.
    pub fn stop_waiting_message(
        &self,
        thread_id: &str,
        message_id: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE queued_turn_promotions
             SET state = 'cancelled', claim_owner = 'stopped', updated_at = ?3
             WHERE thread_id = ?1 AND message_id = ?2 AND state IN ('queued', 'promoting')",
            params![thread_id, message_id, now_iso()],
        )?;
        Ok(())
    }

    /// The messages that still wait, in the order they were sent. Only this server names a turn
    /// in the event, so what an old TypeScript server left behind is not sent much later.
    pub fn waiting_messages(&self) -> Result<Vec<WaitingMessage>, SqliteStoreError> {
        let mut rows = self.conn.prepare(
            "SELECT q.thread_id, q.message_id, e.sequence, e.payload_json
             FROM queued_turn_promotions q
             JOIN orchestration_events e ON e.sequence = q.queued_event_sequence
             JOIN projection_threads t ON t.thread_id = q.thread_id
             JOIN projection_thread_messages m
               ON m.thread_id = q.thread_id AND m.message_id = q.message_id
             WHERE q.state IN ('queued', 'promoting')
               AND t.deleted_at IS NULL AND t.archived_at IS NULL
               AND json_extract(e.payload_json, '$.turnId') IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM projection_turns started
                 WHERE started.thread_id = q.thread_id
                   AND started.pending_message_id = q.message_id)
             ORDER BY q.queued_event_sequence",
        )?;
        let rows = rows.query_map([], |row| {
            Ok(WaitingMessage {
                thread_id: row.get(0)?,
                message_id: row.get(1)?,
                sequence: row.get(2)?,
                queued: serde_json::from_str(&row.get::<_, String>(3)?).unwrap_or_default(),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}
