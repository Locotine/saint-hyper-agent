//! Questions a message asks without waiting, and their answers (`async_user_input_json`).

use rusqlite::{params, OptionalExtension};
use serde_json::Value;

use crate::{SqliteStore, SqliteStoreError};

impl SqliteStore {
    /// The thread a subagent's thread belongs to.
    pub fn thread_parent(&self, thread: &str) -> Result<Option<String>, SqliteStoreError> {
        let parent = self
            .conn
            .query_row(
                "SELECT parent_thread_id FROM projection_threads WHERE thread_id = ?1",
                params![thread],
                |row| row.get(0),
            )
            .optional()?;
        Ok(parent.flatten())
    }

    /// Keeps what the message asks already.
    pub fn set_async_questions(
        &self,
        thread: &str,
        message: &str,
        input: &Value,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE projection_thread_messages
             SET async_user_input_json = COALESCE(async_user_input_json, ?3)
             WHERE thread_id = ?1 AND message_id = ?2",
            params![thread, message, input.to_string()],
        )?;
        Ok(())
    }

    /// `false` when the question is answered already.
    pub fn answer_async_questions(
        &self,
        thread: &str,
        message: &str,
        response: &Value,
    ) -> Result<bool, SqliteStoreError> {
        let changed = self.conn.execute(
            "UPDATE projection_thread_messages
             SET async_user_input_json = json_set(async_user_input_json, '$.response', json(?3))
             WHERE thread_id = ?1 AND message_id = ?2 AND async_user_input_json IS NOT NULL
               AND json_extract(async_user_input_json, '$.response') IS NULL",
            params![thread, message, response.to_string()],
        )?;
        Ok(changed > 0)
    }

    pub fn set_async_answer_sequence(
        &self,
        thread: &str,
        message: &str,
        sequence: i64,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE projection_thread_messages
             SET async_user_input_json = json_set(async_user_input_json, '$.responseSequence', ?3)
             WHERE thread_id = ?1 AND message_id = ?2 AND async_user_input_json IS NOT NULL",
            params![thread, message, sequence],
        )?;
        Ok(())
    }

    /// Opens the questions again whose answer was removed from the conversation.
    pub(crate) fn reopen_async_questions(&self, thread: &str) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE projection_thread_messages
             SET async_user_input_json = json_set(
               json_remove(async_user_input_json, '$.response'), '$.responseSequence',
               (SELECT COALESCE(MAX(sequence), 0) + 1 FROM orchestration_events))
             WHERE thread_id = ?1
               AND json_extract(async_user_input_json, '$.response') IS NOT NULL
               AND NOT EXISTS (
                 SELECT 1 FROM projection_thread_messages answer
                 WHERE answer.thread_id = ?1 AND answer.message_id = json_extract(
                   projection_thread_messages.async_user_input_json, '$.response.messageId'))",
            params![thread],
        )?;
        Ok(())
    }
}
