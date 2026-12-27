//! Phase 2 SQLite store — opens and queries Saint's existing `state.sqlite`
//! database in WAL mode without requiring any schema reset.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use thiserror::Error;

mod legacy;
pub mod token_stats;
pub mod repo;
pub mod repo_agent_gateway;
pub mod repo_client_ownership;
pub mod repo_cyber_security;
pub mod repo_external_mcp;
pub mod repo_features;
pub mod repo_file_library;
pub mod repo_hub_work;
pub mod repo_project_agent;
pub mod repo_runtime_events;
mod repo_async_questions;
pub mod repo_attachments;
pub mod repo_startup;
pub mod repo_queue;

pub const CANONICAL_SCHEMA_SQL: &str = include_str!("schema.sql");

/// Pull requests and issues one project can pin.
pub const MAX_PROJECT_PINS: i64 = 20;

#[derive(Debug, Error)]
pub enum SqliteStoreError {
    #[error("Unrecognized SQLite migration history at version {0}")]
    Lineage(i64),
    #[error("Invalid model selection JSON during SQLite migration 35")]
    InvalidModel,
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRow {
    pub project_id: String,
    pub kind: String,
    pub title: String,
    pub workspace_root: String,
    pub default_model_selection_json: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadRow {
    pub thread_id: String,
    pub project_id: String,
    pub title: String,
    pub model_selection_json: String,
    pub runtime_mode: String,
    pub interaction_mode: String,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    pub latest_turn_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoRow {
    pub todo_id: String,
    pub title: String,
    pub notes: String,
    pub priority: String,
    pub project_id: Option<String>,
    pub due_date: Option<String>,
    pub thread_id: Option<String>,
    pub completed_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowRunRow {
    pub flow_id: String,
    pub project_id: String,
    pub status: String,
    pub revision: i64,
    pub record_json: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRow {
    pub automation_id: String,
    pub project_id: String,
    pub name: String,
    pub prompt: String,
    pub enabled: bool,
    pub mode: String,
    pub model_selection_json: String,
    pub runtime_mode: String,
    pub next_run_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub archived_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestrationEventRow {
    pub sequence: i64,
    pub event_id: String,
    pub aggregate_kind: String,
    pub stream_id: String,
    pub stream_version: i64,
    pub event_type: String,
    pub occurred_at: String,
    pub command_id: Option<String>,
    pub causation_event_id: Option<String>,
    pub correlation_id: Option<String>,
    pub actor_kind: String,
    pub payload_json: String,
    pub metadata_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewOrchestrationEvent {
    pub event_id: String,
    pub aggregate_kind: String,
    pub stream_id: String,
    pub stream_version: i64,
    pub event_type: String,
    pub occurred_at: String,
    pub command_id: Option<String>,
    pub causation_event_id: Option<String>,
    pub correlation_id: Option<String>,
    pub actor_kind: String,
    pub payload_json: String,
    pub metadata_json: String,
}

pub struct SqliteStore {
    conn: Connection,
}

impl SqliteStore {
    pub fn open(path: &Path) -> Result<Self, SqliteStoreError> {
        let conn = Connection::open(path)?;
        configure_connection(&conn)?;
        Ok(Self { conn })
    }

    /// Opens the store and upgrades tracked TypeScript schemas before installing the current schema.
    pub fn open_and_migrate(path: &Path) -> Result<Self, SqliteStoreError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let store = Self::open(path)?;
        store.run_migrations()?;
        Ok(store)
    }

    /// Runs the idempotent canonical schema SQL against this connection.
    pub fn run_migrations(&self) -> Result<(), SqliteStoreError> {
        let tx = self.conn.unchecked_transaction()?;
        legacy::upgrade(&tx)?;
        tx.execute_batch(CANONICAL_SCHEMA_SQL)?;
        tx.execute_batch("INSERT OR IGNORE INTO orchestration_consumer_state(consumer_name,last_acked_sequence,created_at,updated_at)
        SELECT 'provider-command-reactor.v1',COALESCE(MAX(sequence),0),strftime('%Y-%m-%dT%H:%M:%fZ','now'),strftime('%Y-%m-%dT%H:%M:%fZ','now') FROM orchestration_events;
        INSERT OR IGNORE INTO provider_runtime_event_consumers(consumer_name,last_acked_sequence,created_at,updated_at)
        VALUES('provider-runtime-ingestion.v1',0,strftime('%Y-%m-%dT%H:%M:%fZ','now'),strftime('%Y-%m-%dT%H:%M:%fZ','now'));")?;
        // CREATE TABLE IF NOT EXISTS leaves existing TypeScript tables untouched (130?144).
        for (table, column, definition) in [
            (
                "pull_request_auto_fix",
                "requested_pull_request_url",
                "TEXT",
            ),
            (
                "projection_projects",
                "additional_folders_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "projection_turns",
                "started_without_git_workspace",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("projection_threads", "fork_source_message_id", "TEXT"),
            (
                "cyber_security_findings",
                "source",
                "TEXT NOT NULL DEFAULT 'review'",
            ),
            ("cyber_security_scanner_runs", "attention", "TEXT"),
            ("cyber_security_assessments", "steps_json", "TEXT"),
            ("projection_projects", "owner_client_id", "TEXT"),
            ("projection_spaces", "owner_client_id", "TEXT"),
            ("todos", "owner_client_id", "TEXT"),
        ] {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
                [table, column],
                |row| row.get(0),
            )?;
            if !exists {
                tx.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN {column} {definition}"
                ))?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Opens a concurrent-safe read-only connection to a WAL-mode `state.sqlite`.
    /// SQLite WAL readers need `SQLITE_OPEN_READ_WRITE` to map the `-shm` index
    /// alongside a live writer; `PRAGMA query_only = ON` enforces read-only safety.
    pub fn open_read_only(path: &Path) -> Result<Self, SqliteStoreError> {
        let conn = match Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            Ok(c) => c,
            Err(_) => Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?,
        };
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let _ = conn.pragma_update(None, "query_only", "ON");
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self, SqliteStoreError> {
        let conn = Connection::open_in_memory()?;
        configure_connection(&conn)?;
        Ok(Self { conn })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Lists active (non-deleted) projects from `projection_projects`.
    pub fn list_projects(&self) -> Result<Vec<ProjectRow>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT project_id, kind, title, workspace_root, default_model_selection_json, created_at, updated_at, deleted_at
             FROM projection_projects
             WHERE deleted_at IS NULL
             ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(ProjectRow {
                    project_id: row.get(0)?,
                    kind: row.get(1)?,
                    title: row.get(2)?,
                    workspace_root: row.get(3)?,
                    default_model_selection_json: row.get(4)?,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                    deleted_at: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Lists active (non-deleted) threads from `projection_threads`.
    pub fn list_threads(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<ThreadRow>, SqliteStoreError> {
        let (sql, params): (&str, Vec<&str>) = match project_id {
            Some(pid) => (
                "SELECT thread_id, project_id, title, model_selection_json, runtime_mode, interaction_mode, branch, worktree_path, latest_turn_id, created_at, updated_at, deleted_at
                 FROM projection_threads
                 WHERE deleted_at IS NULL AND project_id = ?1
                 ORDER BY updated_at DESC",
                vec![pid],
            ),
            None => (
                "SELECT thread_id, project_id, title, model_selection_json, runtime_mode, interaction_mode, branch, worktree_path, latest_turn_id, created_at, updated_at, deleted_at
                 FROM projection_threads
                 WHERE deleted_at IS NULL
                 ORDER BY updated_at DESC",
                vec![],
            ),
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), |row| {
                Ok(ThreadRow {
                    thread_id: row.get(0)?,
                    project_id: row.get(1)?,
                    title: row.get(2)?,
                    model_selection_json: row.get(3)?,
                    runtime_mode: row.get(4)?,
                    interaction_mode: row.get(5)?,
                    branch: row.get(6)?,
                    worktree_path: row.get(7)?,
                    latest_turn_id: row.get(8)?,
                    created_at: row.get(9)?,
                    updated_at: row.get(10)?,
                    deleted_at: row.get(11)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Lists to-dos from `todos`.
    pub fn list_todos(&self, project_id: Option<&str>) -> Result<Vec<TodoRow>, SqliteStoreError> {
        let (sql, params): (&str, Vec<&str>) = match project_id {
            Some(pid) => (
                "SELECT todo_id, title, notes, priority, project_id, due_date, thread_id, completed_at, created_at, updated_at
                 FROM todos
                 WHERE project_id = ?1
                 ORDER BY created_at DESC",
                vec![pid],
            ),
            None => (
                "SELECT todo_id, title, notes, priority, project_id, due_date, thread_id, completed_at, created_at, updated_at
                 FROM todos
                 ORDER BY created_at DESC",
                vec![],
            ),
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), |row| {
                Ok(TodoRow {
                    todo_id: row.get(0)?,
                    title: row.get(1)?,
                    notes: row.get(2)?,
                    priority: row.get(3)?,
                    project_id: row.get(4)?,
                    due_date: row.get(5)?,
                    thread_id: row.get(6)?,
                    completed_at: row.get(7)?,
                    created_at: row.get(8)?,
                    updated_at: row.get(9)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Lists flow runs from `flow_runs`.
    pub fn list_flow_runs(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<FlowRunRow>, SqliteStoreError> {
        let (sql, params): (&str, Vec<&str>) = match project_id {
            Some(pid) => (
                "SELECT flow_id, project_id, status, revision, record_json, created_at, updated_at
                 FROM flow_runs
                 WHERE project_id = ?1
                 ORDER BY created_at DESC",
                vec![pid],
            ),
            None => (
                "SELECT flow_id, project_id, status, revision, record_json, created_at, updated_at
                 FROM flow_runs
                 ORDER BY created_at DESC",
                vec![],
            ),
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), |row| {
                Ok(FlowRunRow {
                    flow_id: row.get(0)?,
                    project_id: row.get(1)?,
                    status: row.get(2)?,
                    revision: row.get(3)?,
                    record_json: row.get(4)?,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Lists non-archived automation definitions from `automation_definitions`.
    pub fn list_automations(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<AutomationRow>, SqliteStoreError> {
        let (sql, params): (&str, Vec<&str>) = match project_id {
            Some(pid) => (
                "SELECT automation_id, project_id, name, prompt, enabled, mode, model_selection_json, runtime_mode, next_run_at, created_at, updated_at, archived_at
                 FROM automation_definitions
                 WHERE archived_at IS NULL AND project_id = ?1
                 ORDER BY updated_at DESC",
                vec![pid],
            ),
            None => (
                "SELECT automation_id, project_id, name, prompt, enabled, mode, model_selection_json, runtime_mode, next_run_at, created_at, updated_at, archived_at
                 FROM automation_definitions
                 WHERE archived_at IS NULL
                 ORDER BY updated_at DESC",
                vec![],
            ),
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), |row| {
                let enabled_int: i64 = row.get(4)?;
                Ok(AutomationRow {
                    automation_id: row.get(0)?,
                    project_id: row.get(1)?,
                    name: row.get(2)?,
                    prompt: row.get(3)?,
                    enabled: enabled_int != 0,
                    mode: row.get(5)?,
                    model_selection_json: row.get(6)?,
                    runtime_mode: row.get(7)?,
                    next_run_at: row.get(8)?,
                    created_at: row.get(9)?,
                    updated_at: row.get(10)?,
                    archived_at: row.get(11)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Appends one event to `orchestration_events` (mirrors `001_OrchestrationEvents.ts`).
    pub fn append_orchestration_event(
        &self,
        event: &NewOrchestrationEvent,
    ) -> Result<i64, SqliteStoreError> {
        self.conn.execute(
            "INSERT INTO orchestration_events (
                event_id, aggregate_kind, stream_id, stream_version, event_type,
                occurred_at, command_id, causation_event_id, correlation_id,
                actor_kind, payload_json, metadata_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            rusqlite::params![
                event.event_id,
                event.aggregate_kind,
                event.stream_id,
                event.stream_version,
                event.event_type,
                event.occurred_at,
                event.command_id,
                event.causation_event_id,
                event.correlation_id,
                event.actor_kind,
                event.payload_json,
                event.metadata_json,
            ],
        )?;
        let sequence = self.conn.last_insert_rowid();
        if event.event_type == "thread.activity-appended" {
            // An activity without a sequence of its own takes its event's, so a reloaded thread
            // keeps the order it was written in.
            self.conn.execute(
                "UPDATE projection_thread_activities SET sequence = ?1
                 WHERE activity_id = json_extract(?2, '$.activity.id')
                   AND json_extract(?2, '$.activity.sequence') IS NULL",
                rusqlite::params![sequence, event.payload_json],
            )?;
        }
        Ok(sequence)
    }

    /// Reads ordered events for one aggregate stream.
    pub fn list_orchestration_events_by_stream(
        &self,
        aggregate_kind: &str,
        stream_id: &str,
    ) -> Result<Vec<OrchestrationEventRow>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT sequence, event_id, aggregate_kind, stream_id, stream_version, event_type,
                    occurred_at, command_id, causation_event_id, correlation_id,
                    actor_kind, payload_json, metadata_json
             FROM orchestration_events
             WHERE aggregate_kind = ?1 AND stream_id = ?2
             ORDER BY sequence ASC",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![aggregate_kind, stream_id], |row| {
                Ok(OrchestrationEventRow {
                    sequence: row.get(0)?,
                    event_id: row.get(1)?,
                    aggregate_kind: row.get(2)?,
                    stream_id: row.get(3)?,
                    stream_version: row.get(4)?,
                    event_type: row.get(5)?,
                    occurred_at: row.get(6)?,
                    command_id: row.get(7)?,
                    causation_event_id: row.get(8)?,
                    correlation_id: row.get(9)?,
                    actor_kind: row.get(10)?,
                    payload_json: row.get(11)?,
                    metadata_json: row.get(12)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Lists all orchestration events in sequence order (for startup snapshot replay).
    pub fn list_all_orchestration_events(
        &self,
    ) -> Result<Vec<OrchestrationEventRow>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT sequence, event_id, aggregate_kind, stream_id, stream_version, event_type,
                    occurred_at, command_id, causation_event_id, correlation_id,
                    actor_kind, payload_json, metadata_json
             FROM orchestration_events
             ORDER BY sequence ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(OrchestrationEventRow {
                    sequence: row.get(0)?,
                    event_id: row.get(1)?,
                    aggregate_kind: row.get(2)?,
                    stream_id: row.get(3)?,
                    stream_version: row.get(4)?,
                    event_type: row.get(5)?,
                    occurred_at: row.get(6)?,
                    command_id: row.get(7)?,
                    causation_event_id: row.get(8)?,
                    correlation_id: row.get(9)?,
                    actor_kind: row.get(10)?,
                    payload_json: row.get(11)?,
                    metadata_json: row.get(12)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Lists orchestration events strictly after `from_sequence_exclusive`, up to `limit`.
    pub fn list_orchestration_events_after(
        &self,
        from_sequence_exclusive: i64,
        limit: i64,
    ) -> Result<Vec<OrchestrationEventRow>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT sequence, event_id, aggregate_kind, stream_id, stream_version, event_type,
                    occurred_at, command_id, causation_event_id, correlation_id,
                    actor_kind, payload_json, metadata_json
             FROM orchestration_events
             WHERE sequence > ?1
             ORDER BY sequence ASC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![from_sequence_exclusive, limit], |row| {
                Ok(OrchestrationEventRow {
                    sequence: row.get(0)?,
                    event_id: row.get(1)?,
                    aggregate_kind: row.get(2)?,
                    stream_id: row.get(3)?,
                    stream_version: row.get(4)?,
                    event_type: row.get(5)?,
                    occurred_at: row.get(6)?,
                    command_id: row.get(7)?,
                    causation_event_id: row.get(8)?,
                    correlation_id: row.get(9)?,
                    actor_kind: row.get(10)?,
                    payload_json: row.get(11)?,
                    metadata_json: row.get(12)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_thread_orchestration_events_after(
        &self,
        stream_id: &str,
        from_sequence_exclusive: i64,
        limit: i64,
    ) -> Result<Vec<OrchestrationEventRow>, SqliteStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT sequence, event_id, aggregate_kind, stream_id, stream_version, event_type,
                    occurred_at, command_id, causation_event_id, correlation_id,
                    actor_kind, payload_json, metadata_json
             FROM orchestration_events
             WHERE stream_id = ?1 AND sequence > ?2
             ORDER BY sequence ASC
             LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(
                rusqlite::params![stream_id, from_sequence_exclusive, limit],
                |row| {
                    Ok(OrchestrationEventRow {
                        sequence: row.get(0)?,
                        event_id: row.get(1)?,
                        aggregate_kind: row.get(2)?,
                        stream_id: row.get(3)?,
                        stream_version: row.get(4)?,
                        event_type: row.get(5)?,
                        occurred_at: row.get(6)?,
                        command_id: row.get(7)?,
                        causation_event_id: row.get(8)?,
                        correlation_id: row.get(9)?,
                        actor_kind: row.get(10)?,
                        payload_json: row.get(11)?,
                        metadata_json: row.get(12)?,
                    })
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Appends one event to `orchestration_events`, automatically allocating the next
    /// `stream_version` for `(aggregate_kind, stream_id)` so `UNIQUE(aggregate_kind, stream_id, stream_version)`
    /// never collides on existing databases. Returns `(sequence, stream_version)`.
    pub fn append_orchestration_event_auto(
        &self,
        event: &mut NewOrchestrationEvent,
    ) -> Result<(i64, i64), SqliteStoreError> {
        let next_ver: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(stream_version), 0) + 1
             FROM orchestration_events
             WHERE aggregate_kind = ?1 AND stream_id = ?2",
            rusqlite::params![event.aggregate_kind, event.stream_id],
            |row| row.get(0),
        )?;
        event.stream_version = next_ver;
        let seq = self.append_orchestration_event(event)?;
        Ok((seq, next_ver))
    }

    /// Returns total orchestration event count (useful for replay parity checks).
    pub fn orchestration_event_count(&self) -> Result<i64, SqliteStoreError> {
        let count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM orchestration_events", [], |row| {
                    row.get(0)
                })?;
        Ok(count)
    }

    /// Returns the highest persisted orchestration event sequence (0 when empty).
    pub fn orchestration_max_sequence(&self) -> Result<i64, SqliteStoreError> {
        let max_seq: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events",
            [],
            |row| row.get(0),
        )?;
        Ok(max_seq)
    }
}

fn configure_connection(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "cache_size", -16384)?;
    conn.pragma_update(None, "mmap_size", 67_108_864)?;
    conn.pragma_update(None, "wal_autocheckpoint", 1000)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_activity_takes_the_sequence_of_its_event() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.run_migrations().unwrap();
        // Same moment, ids in reverse: only the sequence tells which came first.
        for id in ["b", "a", "b"] {
            store
                .insert_thread_activity(id, "t", None, "info", "k", "s", "{}", None, "now")
                .unwrap();
            store
                .append_orchestration_event_auto(&mut NewOrchestrationEvent {
                    event_id: format!("{id}{}", store.orchestration_max_sequence().unwrap()),
                    aggregate_kind: "thread".into(),
                    stream_id: "t".into(),
                    stream_version: 0,
                    event_type: "thread.activity-appended".into(),
                    occurred_at: "now".into(),
                    command_id: None,
                    causation_event_id: None,
                    correlation_id: None,
                    actor_kind: "server".into(),
                    payload_json: format!(r#"{{"threadId":"t","activity":{{"id":"{id}"}}}}"#),
                    metadata_json: "{}".into(),
                })
                .unwrap();
        }
        let rows = store.list_thread_activities_json("t").unwrap();
        let order: Vec<_> = rows
            .iter()
            .map(|row| (row["id"].as_str().unwrap(), row["sequence"].as_i64().unwrap()))
            .collect();
        assert_eq!(order, [("a", 2), ("b", 3)]);
        assert_eq!(rows[0]["sequenceSource"], "orchestration");
        assert_eq!(store.activity_coverage("t").unwrap(), (3, 0));
    }

    #[test]
    fn selections_of_removed_providers_fall_back_to_codex() {
        let normalized = |mut selection: serde_json::Value| {
            SqliteStore::normalize_model_selection(&mut selection);
            selection
        };
        let codex = serde_json::json!({
            "provider": "codex", "instanceId": "codex", "model": "gpt-6-astra",
        });
        for removed in [
            serde_json::json!({ "provider": "grok", "instanceId": "grok", "model": "grok-4.6",
                "options": { "reasoningEffort": "high" } }),
            serde_json::json!({ "instanceId": "cursor_work", "model": "auto" }),
        ] {
            assert_eq!(normalized(removed), codex);
        }
        let kept = serde_json::json!({ "provider": "opencode", "instanceId": "opencode", "model": "x-ai/grok-4" });
        assert_eq!(normalized(kept.clone()), kept);
    }

    #[test]
    fn provider_delivery_reconciliation_is_atomic_and_state_checked() {
        let db = SqliteStore::open_in_memory().unwrap();
        db.run_migrations().unwrap();
        db.connection().execute_batch("
            INSERT INTO orchestration_events
              (sequence,event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json)
              VALUES (1,'event','thread','t',1,'thread.turn-start-requested','now','user','{}','{}');
            INSERT INTO orchestration_event_deliveries
              (consumer_name,event_sequence,thread_id,state,updated_at)
              VALUES ('provider-command-reactor.v1',1,'t','uncertain','now');
        ").unwrap();
        let reconcile = |id, expected, outcome| {
            db.record_provider_delivery_reconciliation(
                id, 1, "t", expected, outcome, "operator", None,
            )
        };
        assert!(db
            .provider_delivery_blockers(Some("other"), 1)
            .unwrap()
            .is_empty());
        assert!(reconcile("a", "dead", "accepted").unwrap().is_none());
        assert_eq!(
            reconcile("a", "uncertain", "safe_retry").unwrap().unwrap()["state"],
            "retry"
        );
        db.connection()
            .execute("UPDATE orchestration_event_deliveries SET state='dead'", [])
            .unwrap();
        assert!(reconcile("a", "dead", "abandon").is_err());
        let rows = db.provider_delivery_blockers(None, 1).unwrap();
        assert_eq!(rows[0]["lastReconciliationOutcome"], "safe_retry");
        assert_eq!(
            reconcile("b", "dead", "abandon").unwrap().unwrap()["state"],
            "succeeded"
        );
        assert!(db.provider_delivery_blockers(None, 50).unwrap().is_empty());
    }

    #[test]
    fn reads_projects_and_threads_from_saint_schema() {
        let store = SqliteStore::open_in_memory().expect("open");
        store
            .connection()
            .execute_batch(
                "
                CREATE TABLE orchestration_events (
                  sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                  event_id TEXT NOT NULL UNIQUE
                );
                CREATE TABLE projection_projects (
                  project_id TEXT PRIMARY KEY,
                  kind TEXT NOT NULL DEFAULT 'project',
                  title TEXT NOT NULL,
                  workspace_root TEXT NOT NULL,
                  default_model_selection_json TEXT,
                  scripts_json TEXT NOT NULL,
                  created_at TEXT NOT NULL,
                  updated_at TEXT NOT NULL,
                  deleted_at TEXT
                );
                CREATE TABLE projection_threads (
                  thread_id TEXT PRIMARY KEY,
                  project_id TEXT NOT NULL,
                  title TEXT NOT NULL,
                  model_selection_json TEXT NOT NULL,
                  runtime_mode TEXT NOT NULL,
                  interaction_mode TEXT NOT NULL,
                  branch TEXT,
                  worktree_path TEXT,
                  latest_turn_id TEXT,
                  created_at TEXT NOT NULL,
                  updated_at TEXT NOT NULL,
                  deleted_at TEXT
                );
                INSERT INTO projection_projects VALUES
                  ('proj-1', 'project', 'Saint', '/repo/saint', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL),
                  ('proj-deleted', 'project', 'Old', '/repo/old', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
                INSERT INTO projection_threads VALUES
                  ('t-1', 'proj-1', 'Migration', '{\"provider\":\"codex\",\"model\":\"gpt-5.4\"}', 'approval-required', 'default', 'feat/rust-server-migration', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z', NULL);
                INSERT INTO orchestration_events (event_id) VALUES ('ev-1'), ('ev-2');
                ",
            )
            .expect("seed");

        let projects = store.list_projects().expect("projects");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].project_id, "proj-1");

        let threads = store.list_threads(Some("proj-1")).expect("threads");
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].thread_id, "t-1");
        assert_eq!(store.orchestration_event_count().expect("count"), 2);
    }

    #[test]
    fn upgrades_legacy_columns_without_losing_rows() {
        let db = SqliteStore::open_in_memory().unwrap();
        db.run_migrations().unwrap();
        db.connection()
            .execute_batch(
                "ALTER TABLE projection_projects DROP COLUMN owner_client_id;
            ALTER TABLE projection_projects DROP COLUMN additional_folders_json;
            ALTER TABLE projection_threads DROP COLUMN fork_source_message_id;
            ALTER TABLE projection_turns DROP COLUMN started_without_git_workspace;
            ALTER TABLE pull_request_auto_fix DROP COLUMN requested_pull_request_url;
            ALTER TABLE cyber_security_findings DROP COLUMN source;
            ALTER TABLE cyber_security_assessments DROP COLUMN steps_json;
            ALTER TABLE cyber_security_scanner_runs DROP COLUMN attention;
            ALTER TABLE projection_spaces DROP COLUMN owner_client_id;
            ALTER TABLE todos DROP COLUMN owner_client_id;
            INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('p','Legacy','/project','[]','2026','2026');",
            )
            .unwrap();
        db.run_migrations().unwrap();
        db.run_migrations().unwrap();
        db.connection().prepare("SELECT (SELECT fork_source_message_id FROM projection_threads), (SELECT started_without_git_workspace FROM projection_turns), (SELECT requested_pull_request_url FROM pull_request_auto_fix), p.owner_client_id, s.owner_client_id, t.owner_client_id, f.source, a.steps_json, r.attention
            FROM projection_projects p, projection_spaces s, todos t, cyber_security_findings f, cyber_security_assessments a, cyber_security_scanner_runs r").unwrap();
        assert_eq!(
            db.connection()
                .query_row("SELECT count(*) FROM projection_projects WHERE title='Legacy' AND owner_client_id IS NULL AND additional_folders_json='[]'", [], |row| row.get::<_, i64>(0))
                .unwrap(),
             1
        );
    }

    #[test]
    fn canonical_schema_migrates_idempotently_and_supports_repo_crud() {
        let store = SqliteStore::open_in_memory().expect("open mem");
        store.run_migrations().expect("migrate 1");
        store.run_migrations().expect("migrate 2 (idempotent)");

        let table_count: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                [],
                |r| r.get(0),
            )
            .expect("count tables");
        assert!(
            table_count >= 85,
            "expected >= 85 tables, got {table_count}"
        );

        // Todo CRUD
        let todo = serde_json::json!({
            "id": "td-1", "title": "Test Rust", "notes": "notes", "priority": "high",
            "projectId": null, "dueDate": null, "threadId": null, "delegationBaseTurnId": null,
            "linkedAt": null, "completedAt": null, "createdAt": "2026-01-01T00:00:00.000Z",
            "updatedAt": "2026-01-01T00:00:00.000Z", "ownerClientId": null,
        });
        assert!(store.insert_todo(&todo).expect("create todo").is_some());
        assert!(store.insert_todo(&todo).expect("retry todo").is_none());
        assert_eq!(store.list_todos_json().expect("list todos").len(), 1);
        let mut changed = todo.clone();
        changed["title"] = serde_json::json!("Updated");
        changed["updatedAt"] = serde_json::json!("2026-01-01T00:00:01.000Z");
        let saved = store
            .save_todo(&changed, "2026-01-01T00:00:00.000Z")
            .expect("update todo")
            .expect("found");
        assert_eq!(saved["title"], "Updated");
        assert!(store
            .save_todo(&changed, "2026-01-01T00:00:00.000Z")
            .expect("stale update")
            .is_none());
        assert!(store.delete_todo("td-1").expect("delete todo"));

        // Ledger hash-chain verify
        store
            .append_ledger_event("flow.started", "system", Some("f-1"), None, "{}")
            .expect("ledger 1");
        store
            .append_ledger_event("node.done", "coder", Some("f-1"), Some("n-1"), "{}")
            .expect("ledger 2");
        let (intact, count, broken_at) = store.verify_ledger().expect("verify");
        assert!(intact);
        assert_eq!(count, 2);
        assert_eq!(broken_at, None);

        // Auth pairing link + session
        store
            .insert_pairing_link(&repo::AuthPairingLinkRow {
                id: "pl-1".into(),
                credential: "ABC123".into(),
                method: "one-time-token".into(),
                role: "owner".into(),
                subject: "owner-bootstrap".into(),
                label: Some("Test".into()),
                created_at: "2026-01-01T00:00:00Z".into(),
                expires_at: "2099-01-01T00:00:00Z".into(),
                consumed_at: None,
                revoked_at: None,
            })
            .expect("insert pairing");
        assert!(store
            .consume_pairing_link("ABC123", "2026-01-01T00:01:00Z")
            .expect("consume 1")
            .is_some());
        assert!(store
            .consume_pairing_link("ABC123", "2026-01-01T00:01:01Z")
            .expect("consume 2 (already used)")
            .is_none());
    }
}
