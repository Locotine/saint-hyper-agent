//! The messages the file library reads: what the user attached and what agents wrote.

use rusqlite::params;

use crate::{SqliteStore, SqliteStoreError};

/// A message that may have files, with the chat it belongs to.
#[derive(Debug)]
pub struct LibraryMessage {
    /// Newer messages have higher ones.
    pub row: i64,
    pub message_id: String,
    pub from_user: bool,
    pub text: String,
    pub attachments_json: Option<String>,
    pub created_at: String,
    pub thread_id: String,
    pub thread_title: String,
    pub project_id: String,
    /// The folder the chat works in.
    pub folder: Option<String>,
}

impl SqliteStore {
    /// Up to `limit` messages older than row `before`, newest first. Copies a fork or a handoff
    /// made are left out: the chat they come from has them.
    pub fn file_library_messages(
        &self,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<LibraryMessage>, SqliteStoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.rowid, m.message_id, m.role = 'user',
                    CASE WHEN m.role = 'user' THEN ''
                      ELSE COALESCE(json_extract(m.text_json, '$'), m.text) END,
                    m.attachments_json, m.created_at, t.thread_id, t.title, t.project_id,
                                        -- The folder the thread works in, which may be one inside its worktree.
                    CASE WHEN t.working_directory NOT LIKE '%..%'
                        AND substr(replace(t.working_directory, '\', '/'), 1, length(t.worktree_path) + 1)
                          = replace(t.worktree_path, '\', '/') || '/'
                      THEN t.working_directory
                      ELSE COALESCE(t.worktree_path, t.working_directory, p.workspace_root) END

             FROM projection_thread_messages m
             JOIN projection_threads t ON t.thread_id = m.thread_id AND t.deleted_at IS NULL
             LEFT JOIN projection_projects p ON p.project_id = t.project_id
             WHERE m.rowid < ?1 AND m.is_streaming = 0
               AND (m.role = 'assistant' OR m.attachments_json LIKE '[{%')
               AND COALESCE(m.source, '') NOT IN ('fork-import', 'handoff-import')
             ORDER BY m.rowid DESC LIMIT ?2",
        )?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt.query_map(params![before.unwrap_or(i64::MAX), limit], |r| {
            Ok(LibraryMessage {
                row: r.get(0)?,
                message_id: r.get(1)?,
                from_user: r.get(2)?,
                text: r.get(3)?,
                attachments_json: r.get(4)?,
                created_at: r.get(5)?,
                thread_id: r.get(6)?,
                thread_title: r.get(7)?,
                project_id: r.get(8)?,
                folder: r.get(9)?,
            })
        })?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }
}
