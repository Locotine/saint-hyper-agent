//! Attachments nothing uses any more (TypeScript `ManagedAttachments.ts`, cleanup half).
//!
//! A file goes in two steps: its row turns `deleting` with a job, and the job turns the row
//! `deleted` once the file is gone. A crash in between leaves the job to the next pass.

use rusqlite::{params, OptionalExtension};

use crate::{SqliteStore, SqliteStoreError};

/// TypeScript `MANAGED_ATTACHMENT_CLEANUP_MAX_ATTEMPTS`.
pub const MAX_ATTEMPTS: i64 = 8;

/// A message of another thread that shows the attachment too, such as one of a fork.
const USED_ELSEWHERE: &str = "EXISTS (
    SELECT 1 FROM projection_thread_messages m
    WHERE m.attachments_json LIKE '%' || attachment_id || '%' AND m.thread_id <> owner_thread_id)";
const USED: &str = "EXISTS (
    SELECT 1 FROM projection_thread_messages m
    WHERE m.attachments_json LIKE '%' || attachment_id || '%')";

/// A file to delete.
#[derive(Debug, PartialEq)]
pub struct AttachmentJob {
    pub attachment_id: String,
    pub relative_path: String,
    pub attempts: i64,
}

impl SqliteStore {
    /// Gives up every attachment of a deleted thread.
    pub fn release_thread_attachments(
        &self,
        thread: &str,
        now: &str,
    ) -> Result<usize, SqliteStoreError> {
        let which = format!(
            "owner_thread_id = ?3 AND state IN ('uploading', 'staged', 'claimed')
             AND NOT {USED_ELSEWHERE}"
        );
        self.release_attachments(&which, thread, "thread-deleted", now)
    }

    /// Gives up the sent attachments of a thread whose messages are gone.
    pub fn release_unused_attachments(
        &self,
        thread: &str,
        now: &str,
    ) -> Result<usize, SqliteStoreError> {
        let which = format!("owner_thread_id = ?3 AND state = 'claimed' AND NOT {USED}");
        self.release_attachments(&which, thread, "projection-pruned", now)
    }

    /// Gives up what was uploaded and never sent, and what a deleted thread left to a fork that no
    /// longer shows it either. An upload still `uploading` since before `cutoff` has failed.
    pub fn release_expired_attachments(
        &self,
        cutoff: &str,
        now: &str,
    ) -> Result<usize, SqliteStoreError> {
        let which = format!(
            "((state = 'staged' AND staging_expires_at <= ?2)
              OR (state = 'uploading' AND updated_at <= ?3)
              OR (state = 'claimed' AND updated_at <= ?3 AND NOT EXISTS (
                    SELECT 1 FROM projection_threads t
                    WHERE t.thread_id = owner_thread_id AND t.deleted_at IS NULL)))
             AND NOT {USED}"
        );
        self.release_attachments(&which, cutoff, "staging-expired", now)
    }

    /// `which` may use `?2`, the time, and `?3`, `value`.
    fn release_attachments(
        &self,
        which: &str,
        value: &str,
        reason: &str,
        now: &str,
    ) -> Result<usize, SqliteStoreError> {
        let transaction = self.conn.unchecked_transaction()?;
        let released = transaction.execute(
            &format!(
                "UPDATE managed_attachment_blobs
                 SET state = 'deleting', delete_reason = ?1, delete_requested_at = ?2, updated_at = ?2
                 WHERE {which}"
            ),
            params![reason, now, value],
        )?;
        if released > 0 {
            transaction.execute(
                "INSERT INTO managed_attachment_cleanup_jobs
                   (attachment_id, reason, next_attempt_at, created_at, updated_at)
                 SELECT attachment_id, delete_reason, ?1, ?1, ?1
                 FROM managed_attachment_blobs WHERE state = 'deleting'
                 ON CONFLICT (attachment_id) DO NOTHING",
                params![now],
            )?;
        }
        transaction.commit()?;
        Ok(released)
    }

    pub fn due_attachment_jobs(&self, now: &str) -> Result<Vec<AttachmentJob>, SqliteStoreError> {
        let mut statement = self.conn.prepare(
            "SELECT jobs.attachment_id, blobs.relative_path, jobs.attempt_count
             FROM managed_attachment_cleanup_jobs jobs
             JOIN managed_attachment_blobs blobs USING (attachment_id)
             WHERE blobs.state = 'deleting' AND jobs.attempt_count < ?1
               AND jobs.next_attempt_at <= ?2
             ORDER BY jobs.next_attempt_at, jobs.attachment_id",
        )?;
        let jobs = statement.query_map(params![MAX_ATTEMPTS, now], |row| {
            Ok(AttachmentJob {
                attachment_id: row.get(0)?,
                relative_path: row.get(1)?,
                attempts: row.get(2)?,
            })
        })?;
        Ok(jobs.collect::<Result<_, _>>()?)
    }

    /// The file is gone.
    pub fn complete_attachment_job(&self, id: &str, now: &str) -> Result<(), SqliteStoreError> {
        let transaction = self.conn.unchecked_transaction()?;
        transaction.execute(
            "UPDATE managed_attachment_blobs SET state = 'deleted', deleted_at = ?2, updated_at = ?2
             WHERE attachment_id = ?1 AND state = 'deleting'",
            params![id, now],
        )?;
        transaction.execute(
            "DELETE FROM managed_attachment_cleanup_jobs WHERE attachment_id = ?1",
            params![id],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// The file could not be deleted; tries again at `next`.
    pub fn retry_attachment_job(
        &self,
        id: &str,
        error: &str,
        next: &str,
        now: &str,
    ) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "UPDATE managed_attachment_cleanup_jobs
             SET attempt_count = attempt_count + 1, next_attempt_at = ?3, last_error = ?2,
                 lease_owner = NULL, lease_expires_at = NULL, updated_at = ?4
             WHERE attachment_id = ?1",
            params![id, error, next, now],
        )?;
        Ok(())
    }

    /// Forgets attachments deleted before `cutoff`.
    pub fn forget_deleted_attachments(&self, cutoff: &str) -> Result<(), SqliteStoreError> {
        self.conn.execute(
            "DELETE FROM managed_attachment_blobs WHERE state = 'deleted' AND deleted_at <= ?1",
            params![cutoff],
        )?;
        Ok(())
    }

    /// Whether a message shows the attachment, apart from those of `except_thread`.
    pub fn attachment_in_use(
        &self,
        id: &str,
        except_thread: Option<&str>,
    ) -> Result<bool, SqliteStoreError> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM projection_thread_messages
                 WHERE attachments_json LIKE '%' || ?1 || '%' AND thread_id IS NOT ?2 LIMIT 1",
                params![id, except_thread],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }
}
