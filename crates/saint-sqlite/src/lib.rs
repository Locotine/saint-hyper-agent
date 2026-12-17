//! Phase 2 SQLite store — opens and queries Saint's existing `state.sqlite`
//! database in WAL mode without requiring any schema reset.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SqliteStoreError {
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
    pub default_model: Option<String>,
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
    pub model: String,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    pub latest_turn_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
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

    pub fn open_read_only(path: &Path) -> Result<Self, SqliteStoreError> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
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
            "SELECT project_id, kind, title, workspace_root, default_model, created_at, updated_at, deleted_at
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
                    default_model: row.get(4)?,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                    deleted_at: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Lists active (non-deleted) threads from `projection_threads`.
    pub fn list_threads(&self, project_id: Option<&str>) -> Result<Vec<ThreadRow>, SqliteStoreError> {
        let (sql, params): (&str, Vec<&str>) = match project_id {
            Some(pid) => (
                "SELECT thread_id, project_id, title, model, branch, worktree_path, latest_turn_id, created_at, updated_at, deleted_at
                 FROM projection_threads
                 WHERE deleted_at IS NULL AND project_id = ?1
                 ORDER BY updated_at DESC",
                vec![pid],
            ),
            None => (
                "SELECT thread_id, project_id, title, model, branch, worktree_path, latest_turn_id, created_at, updated_at, deleted_at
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
                    model: row.get(3)?,
                    branch: row.get(4)?,
                    worktree_path: row.get(5)?,
                    latest_turn_id: row.get(6)?,
                    created_at: row.get(7)?,
                    updated_at: row.get(8)?,
                    deleted_at: row.get(9)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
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
}

fn configure_connection(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
                  default_model TEXT,
                  scripts_json TEXT NOT NULL,
                  created_at TEXT NOT NULL,
                  updated_at TEXT NOT NULL,
                  deleted_at TEXT
                );
                CREATE TABLE projection_threads (
                  thread_id TEXT PRIMARY KEY,
                  project_id TEXT NOT NULL,
                  title TEXT NOT NULL,
                  model TEXT NOT NULL,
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
                  ('t-1', 'proj-1', 'Migration', 'gpt-5.4', 'feat/rust-server-migration', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z', NULL);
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
}
