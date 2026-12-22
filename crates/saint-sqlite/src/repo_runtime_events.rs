//! Writes the provider runtime journal (TypeScript `ProviderRuntimeEventRepository`): what
//! providers reported, for diagnostics and gateway completion checks. Rust projects an event
//! while it records it, so every stored row is already accepted.

use rusqlite::{params, OptionalExtension};

use crate::{SqliteStore, SqliteStoreError};

/// Accepted events kept for diagnostics, beyond those of open turns.
const RETAIN_ACCEPTED: i64 = 512;

pub struct NewRuntimeEvent<'a> {
    pub event_id: &'a str,
    pub thread_id: &'a str,
    pub turn_id: Option<&'a str>,
    pub event_type: &'a str,
    pub event_json: &'a str,
    pub persisted_at: &'a str,
}

impl SqliteStore {
    /// Appends one event, tracks whether its turn is open, and drops history that no open turn
    /// and not the diagnostic tail needs.
    pub fn append_runtime_event(&self, event: &NewRuntimeEvent) -> Result<i64, SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO provider_runtime_events
               (event_id, thread_id, turn_id, event_type, event_json, persisted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                event.event_id,
                event.thread_id,
                event.turn_id,
                event.event_type,
                event.event_json,
                event.persisted_at
            ],
        )?;
        let sequence = tx.last_insert_rowid();
        tx.execute(
            "UPDATE provider_runtime_event_consumers
             SET last_acked_sequence = ?1, updated_at = ?2 WHERE last_acked_sequence < ?1",
            params![sequence, event.persisted_at],
        )?;
        let turn_ended = matches!(event.event_type, "turn.completed" | "turn.aborted");
        let thread_ended = matches!(event.event_type, "session.exited" | "runtime.error");
        match event.turn_id {
            // Subagent threads record under the turn that started them and end with it.
            Some(turn) if turn_ended => {
                tx.execute(
                    "DELETE FROM provider_runtime_open_turns WHERE turn_id = ?1",
                    [turn],
                )?;
            }
            Some(turn) if thread_ended => {
                tx.execute(
                    "DELETE FROM provider_runtime_open_turns WHERE thread_id = ?1 AND turn_id = ?2",
                    [event.thread_id, turn],
                )?;
            }
            Some(turn) => {
                tx.execute(
                    "INSERT INTO provider_runtime_open_turns
                       (thread_id, turn_id, first_sequence, updated_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (thread_id, turn_id) DO UPDATE SET updated_at = excluded.updated_at",
                    params![event.thread_id, turn, sequence, event.persisted_at],
                )?;
            }
            None if thread_ended => {
                tx.execute(
                    "DELETE FROM provider_runtime_open_turns WHERE thread_id = ?1",
                    [event.thread_id],
                )?;
            }
            None => {}
        }
        // A finished turn frees its rows at once; a long one is not rescanned for every event.
        if turn_ended || thread_ended || sequence % RETAIN_ACCEPTED == 0 {
            sweep(&tx)?;
        }
        tx.commit()?;
        Ok(sequence)
    }

    /// Forgets turns that ended without a terminal event, as after a crash.
    pub fn prune_settled_runtime_turns(&self) -> Result<(), SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM provider_runtime_open_turns AS open_turn
             WHERE NOT EXISTS (
               SELECT 1 FROM projection_turns AS turn
               JOIN projection_threads AS thread ON thread.thread_id = turn.thread_id
               WHERE turn.turn_id = open_turn.turn_id AND thread.deleted_at IS NULL
                 AND turn.state NOT IN ('interrupted', 'completed', 'error'))",
            [],
        )?;
        sweep(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// The provider and instance a thread's events come from.
    pub fn runtime_event_source(
        &self,
        thread_id: &str,
    ) -> Result<Option<(String, Option<String>)>, SqliteStoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT COALESCE(session.provider_name,
                          json_extract(thread.model_selection_json, '$.provider')),
                        COALESCE(session.provider_instance_id,
                          json_extract(thread.model_selection_json, '$.instanceId'))
                 FROM projection_threads AS thread
                 LEFT JOIN projection_thread_sessions AS session USING (thread_id)
                 WHERE thread.thread_id = ?1",
                [thread_id],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get(1)?)),
            )
            .optional()?
            .and_then(|(provider, instance)| Some((provider?, instance))))
    }

    /// The type an item was started with; later provider updates may leave it out.
    pub fn runtime_item_type(
        &self,
        thread_id: &str,
        item_id: &str,
    ) -> Result<Option<String>, SqliteStoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT json_extract(event_json, '$.payload.itemType')
                 FROM provider_runtime_events
                 WHERE thread_id = ?1 AND event_type = 'item.started'
                   AND json_extract(event_json, '$.itemId') = ?2
                 ORDER BY sequence DESC LIMIT 1",
                [thread_id, item_id],
                |row| row.get(0),
            )
            .optional()?)
    }
}

fn sweep(conn: &rusqlite::Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM provider_runtime_events AS event
         WHERE event.sequence <= (SELECT sequence FROM provider_runtime_events
                                  ORDER BY sequence DESC LIMIT 1 OFFSET ?1)
           AND NOT EXISTS (SELECT 1 FROM provider_runtime_open_turns AS open_turn
             WHERE open_turn.thread_id = event.thread_id AND open_turn.turn_id = event.turn_id
               AND event.sequence >= open_turn.first_sequence)",
        [RETAIN_ACCEPTED],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn append(db: &SqliteStore, id: usize, turn: Option<&str>, event_type: &str) -> i64 {
        db.append_runtime_event(&NewRuntimeEvent {
            event_id: &format!("e-{id}"),
            thread_id: "t",
            turn_id: turn,
            event_type,
            event_json: "{}",
            persisted_at: "2026-12-22T00:00:00.000Z",
        })
        .unwrap()
    }

    #[test]
    fn open_turns_keep_their_history_until_they_end() {
        let db = SqliteStore::open_in_memory().unwrap();
        db.run_migrations().unwrap();
        for id in 0..1_100 {
            append(&db, id, Some("turn"), "content.delta");
        }
        assert_eq!(db.runtime_event_coverage("t").unwrap().0, 1_100);
        append(&db, 1_100, Some("turn"), "turn.completed");
        let (retained, oldest, newest) = db.runtime_event_coverage("t").unwrap();
        assert_eq!((retained, newest), (RETAIN_ACCEPTED, 1_101));
        assert_eq!(oldest, Some(1_101 - RETAIN_ACCEPTED + 1));
        assert!(db.gateway_child_output_settled("t").unwrap());
    }

    #[test]
    fn a_turn_left_open_by_a_crash_is_forgotten_at_startup() {
        let db = SqliteStore::open_in_memory().unwrap();
        db.run_migrations().unwrap();
        for id in 0..600 {
            append(&db, id, Some("lost"), "content.delta");
        }
        db.prune_settled_runtime_turns().unwrap();
        assert_eq!(db.runtime_event_coverage("t").unwrap().0, RETAIN_ACCEPTED);
    }
}
