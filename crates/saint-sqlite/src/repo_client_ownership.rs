//! Per-client ownership reads and writes for a server shared by several remote desktops.
//!
//! Only projects and spaces record an owner (`owner_client_id`); a thread belongs to its
//! project's owner. `NULL` is "unowned": everything on an unscoped server, and data from
//! before scoping. These helpers read just the columns the ownership checks need, so a
//! check never loads thread messages or activities.

use rusqlite::{params, OptionalExtension};

use crate::{SqliteStore, SqliteStoreError};

/// A live project as the ownership checks see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedProjectRow {
    pub id: String,
    pub owner_client_id: Option<String>,
    pub workspace_root: String,
    pub additional_folders: Vec<String>,
}

/// A live space as the ownership checks see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedSpaceRow {
    pub id: String,
    pub owner_client_id: Option<String>,
}

/// The thread state managed-worktree retention reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedWorktreeThreadRow {
    pub id: String,
    pub archived_at: Option<String>,
    pub deleted_at: Option<String>,
    pub worktree_path: Option<String>,
    pub associated_worktree_path: Option<String>,
    /// The newest message or turn. Archiving moves `updated_at`, so it does not count.
    pub last_activity_at: Option<String>,
}

/// A live thread as the ownership checks see it (its folders and project).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedThreadRow {
    pub id: String,
    pub project_id: String,
    pub worktree_path: Option<String>,
    pub working_directory: Option<String>,
    pub associated_worktree_path: Option<String>,
}

impl SqliteStore {
    /// Live (not soft-deleted) projects with their owner and folders.
    pub fn list_owned_project_rows(&self) -> Result<Vec<OwnedProjectRow>, SqliteStoreError> {
        let mut stmt = self.connection().prepare(
            "SELECT project_id, owner_client_id, workspace_root, additional_folders_json
             FROM projection_projects WHERE deleted_at IS NULL",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let folders: Option<String> = r.get(3)?;
                Ok(OwnedProjectRow {
                    id: r.get(0)?,
                    owner_client_id: r.get(1)?,
                    workspace_root: r.get(2)?,
                    additional_folders: folders
                        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                        .unwrap_or_default(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Live spaces with their owner.
    pub fn list_owned_space_rows(&self) -> Result<Vec<OwnedSpaceRow>, SqliteStoreError> {
        let mut stmt = self.connection().prepare(
            "SELECT space_id, owner_client_id FROM projection_spaces WHERE deleted_at IS NULL",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(OwnedSpaceRow {
                    id: r.get(0)?,
                    owner_client_id: r.get(1)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Live threads with their project and folders.
    pub fn list_owned_thread_rows(&self) -> Result<Vec<OwnedThreadRow>, SqliteStoreError> {
        let mut stmt = self.connection().prepare(
            "SELECT thread_id, project_id, worktree_path, working_directory, associated_worktree_path
             FROM projection_threads WHERE deleted_at IS NULL",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(OwnedThreadRow {
                    id: r.get(0)?,
                    project_id: r.get(1)?,
                    worktree_path: r.get(2)?,
                    working_directory: r.get(3)?,
                    associated_worktree_path: r.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// TypeScript `listManagedWorktreeThreads`: every thread that records a worktree,
    /// soft-deleted ones included, oldest first.
    pub fn list_managed_worktree_threads(
        &self,
    ) -> Result<Vec<ManagedWorktreeThreadRow>, SqliteStoreError> {
        let mut stmt = self.connection().prepare(
            "SELECT thread_id, archived_at, deleted_at, worktree_path, associated_worktree_path,
               MAX(created_at, COALESCE(latest_user_message_at, created_at), COALESCE(
                 (SELECT MAX(COALESCE(turn.completed_at, turn.started_at, turn.requested_at))
                  FROM projection_turns AS turn
                  WHERE turn.thread_id = projection_threads.thread_id), created_at))
             FROM projection_threads
             WHERE worktree_path IS NOT NULL OR associated_worktree_path IS NOT NULL
             ORDER BY created_at ASC, thread_id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ManagedWorktreeThreadRow {
                    id: r.get(0)?,
                    archived_at: r.get(1)?,
                    deleted_at: r.get(2)?,
                    worktree_path: r.get(3)?,
                    associated_worktree_path: r.get(4)?,
                    last_activity_at: r.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The `archivedAt` of the thread's `thread.archived` event at `sequence`, if that event
    /// is one (TypeScript `validateArchiveWorktreeRemoval`).
    pub fn thread_archive_event_at(
        &self,
        thread_id: &str,
        sequence: i64,
    ) -> Result<Option<String>, SqliteStoreError> {
        let archived_at: Option<Option<String>> = self
            .connection()
            .query_row(
                "SELECT json_extract(payload_json, '$.archivedAt') FROM orchestration_events
                 WHERE sequence = ?1 AND aggregate_kind = 'thread' AND stream_id = ?2
                   AND event_type = 'thread.archived'",
                params![sequence, thread_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(archived_at.flatten().filter(|at| !at.is_empty()))
    }

    /// The thread's current `archived_at`, `None` when it is not archived or is gone.
    pub fn live_thread_archived_at(
        &self,
        thread_id: &str,
    ) -> Result<Option<String>, SqliteStoreError> {
        let archived_at: Option<Option<String>> = self
            .connection()
            .query_row(
                "SELECT archived_at FROM projection_threads
                 WHERE thread_id = ?1 AND deleted_at IS NULL",
                params![thread_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(archived_at.flatten())
    }

    /// Records the client a project was created under. `None` leaves it unowned.
    pub fn set_project_owner_client_id(
        &self,
        project_id: &str,
        owner_client_id: Option<&str>,
    ) -> Result<(), SqliteStoreError> {
        self.connection().execute(
            "UPDATE projection_projects SET owner_client_id = ?2 WHERE project_id = ?1",
            params![project_id, owner_client_id],
        )?;
        Ok(())
    }

    /// The live project on `workspace_root` owned by `owner_client_id` (`None` matches
    /// unowned projects). One project per folder holds per client on a shared server.
    pub fn find_project_by_workspace_root_for_owner(
        &self,
        workspace_root: &str,
        owner_client_id: Option<&str>,
    ) -> Result<Option<String>, SqliteStoreError> {
        self.connection()
            .query_row(
                "SELECT project_id FROM projection_projects
                 WHERE workspace_root = ?1 AND deleted_at IS NULL AND owner_client_id IS ?2",
                params![workspace_root, owner_client_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> SqliteStore {
        let store = SqliteStore::open_in_memory().unwrap();
        store.run_migrations().unwrap();
        store
    }

    #[test]
    fn project_owner_is_persisted_and_read_back() {
        let db = store();
        db.upsert_project(
            "p-a", "project", "A", "/work/a", None, "[]", false, None, "2026", "2026",
        )
        .unwrap();
        db.set_project_owner_client_id("p-a", Some("desk-a-0123abcd"))
            .unwrap();

        let json = db.get_project_json("p-a").unwrap().unwrap();
        assert_eq!(json["ownerClientId"], "desk-a-0123abcd");
        let listed = db.list_projects_json().unwrap();
        assert_eq!(listed[0]["ownerClientId"], "desk-a-0123abcd");
        let rows = db.list_owned_project_rows().unwrap();
        assert_eq!(rows[0].owner_client_id.as_deref(), Some("desk-a-0123abcd"));

        // A re-upsert (meta changes) keeps the recorded owner.
        db.upsert_project(
            "p-a", "project", "A2", "/work/a", None, "[]", false, None, "2026", "2027",
        )
        .unwrap();
        assert_eq!(
            db.get_project_json("p-a").unwrap().unwrap()["ownerClientId"],
            "desk-a-0123abcd"
        );
    }

    #[test]
    fn unowned_projects_read_null_owner() {
        let db = store();
        db.upsert_project(
            "p-n", "project", "N", "/work/n", None, "[]", false, None, "2026", "2026",
        )
        .unwrap();
        assert!(db.get_project_json("p-n").unwrap().unwrap()["ownerClientId"].is_null());
    }

    #[test]
    fn workspace_root_lookup_is_per_owner() {
        let db = store();
        db.upsert_project(
            "p-a", "project", "A", "/shared", None, "[]", false, None, "2026", "2026",
        )
        .unwrap();
        db.set_project_owner_client_id("p-a", Some("desk-a-0123abcd"))
            .unwrap();
        assert_eq!(
            db.find_project_by_workspace_root_for_owner("/shared", Some("desk-a-0123abcd"))
                .unwrap()
                .as_deref(),
            Some("p-a")
        );
        assert_eq!(
            db.find_project_by_workspace_root_for_owner("/shared", Some("desk-b-0123abcd"))
                .unwrap(),
            None
        );
        assert_eq!(
            db.find_project_by_workspace_root_for_owner("/shared", None)
                .unwrap(),
            None
        );
    }

    #[test]
    fn scoped_thread_search_only_returns_the_owners_threads() {
        let db = store();
        for (pid, owner) in [("p-a", "desk-a-0123abcd"), ("p-b", "desk-b-0123abcd")] {
            db.upsert_project(
                pid,
                "project",
                pid,
                &format!("/w/{pid}"),
                None,
                "[]",
                false,
                None,
                "2026",
                "2026",
            )
            .unwrap();
            db.set_project_owner_client_id(pid, Some(owner)).unwrap();
        }
        db.connection()
            .execute_batch(
                "INSERT INTO projection_threads (thread_id, project_id, title, runtime_mode, interaction_mode, created_at, updated_at, env_mode)
                   VALUES ('t-a','p-a','A','full-access','default','2026','2026','local'),
                          ('t-b','p-b','B','full-access','default','2026','2027','local');
                 INSERT INTO projection_thread_messages (message_id, thread_id, role, text, is_streaming, created_at, updated_at)
                   VALUES ('m-a','t-a','user','needle here',0,'2026','2026'),
                          ('m-b','t-b','user','needle there',0,'2026','2026');",
            )
            .unwrap();
        let tokens = vec!["needle".to_string()];
        let all = db.search_thread_messages(&tokens, 10).unwrap();
        assert_eq!(all.len(), 2);
        let scoped = db
            .search_thread_messages_for_owner(&tokens, 10, Some("desk-a-0123abcd"))
            .unwrap();
        assert_eq!(
            scoped.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
            vec!["t-a"]
        );
    }
}
