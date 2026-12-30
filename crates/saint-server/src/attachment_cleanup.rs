//! Deletes the files of attachments nothing uses any more (TypeScript
//! `managedAttachmentCleanup.ts` and `runAttachmentSideEffects` of `ProjectionPipeline.ts`).

use std::{io::ErrorKind, path::Path, time::Duration};

use chrono::{SecondsFormat, Utc};
use saint_sqlite::{repo_attachments::MAX_ATTEMPTS, SqliteStore, SqliteStoreError};

use crate::AppState;

const INTERVAL: Duration = Duration::from_secs(5 * 60);
/// TypeScript `MANAGED_ATTACHMENT_WRITING_LEASE_MS`.
const UPLOAD_LIMIT: Duration = Duration::from_secs(10 * 60);
/// TypeScript `MANAGED_ATTACHMENT_TOMBSTONE_RETENTION_MS`.
const REMEMBER_DELETED: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// TypeScript `ATTACHMENT_ID_THREAD_SEGMENT_MAX_CHARS`.
const SEGMENT_CHARS: usize = 80;

fn iso(at: chrono::DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Cleans up at start and every few minutes.
pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        loop {
            let state = state.clone();
            let work = move || {
                sweep(&state);
                crate::terminal_images::sweep(&state.config.terminal_images_dir());
            };
            let _ = tokio::task::spawn_blocking(work).await;
            tokio::time::sleep(INTERVAL).await;
        }
    });
}

/// Which attachments of a thread to give up.
#[derive(Clone, Copy, PartialEq)]
pub enum Release {
    /// All, because the thread is deleted.
    All,
    /// Those whose messages are gone.
    Unused,
}

/// Gives up attachments of a thread and deletes their files in the background.
pub fn release(state: &AppState, thread: &str, what: Release) {
    let (state, thread) = (state.clone(), thread.to_string());
    let work = move || {
        if let Err(error) = release_now(&state, &thread, what) {
            tracing::warn!(%error, "Could not give up the attachments of a thread");
        }
        sweep(&state);
    };
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => drop(runtime.spawn_blocking(work)),
        Err(_) => work(),
    }
}

fn release_now(state: &AppState, thread: &str, what: Release) -> Result<(), SqliteStoreError> {
    let Some(db) = &state.db else { return Ok(()) };
    let lock = || db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = iso(Utc::now());
    match what {
        Release::All => lock().release_thread_attachments(thread, &now)?,
        Release::Unused => lock().release_unused_attachments(thread, &now)?,
    };
    // Older versions kept files named after the thread beside the managed ones.
    let except = (what == Release::All).then_some(thread);
    let files = std::fs::read_dir(&state.config.attachments_dir);
    for file in files.into_iter().flatten().flatten() {
        let name = file.file_name().to_string_lossy().into_owned();
        let Some(id) = legacy_id(&name, thread) else {
            continue;
        };
        let is_file = file.file_type().is_ok_and(|kind| kind.is_file());
        if is_file && !lock().attachment_in_use(id, except)? {
            let _ = std::fs::remove_file(file.path());
        }
    }
    Ok(())
}

/// The attachment id of a file `<thread>-<uuid>.<extension>` of this thread.
fn legacy_id<'a>(name: &'a str, thread: &str) -> Option<&'a str> {
    let (id, _) = name.rsplit_once('.')?;
    let cut = id.len().checked_sub(37)?;
    let (owner, uuid) = (id.get(..cut)?, id.get(cut + 1..)?);
    let matches = id.as_bytes()[cut] == b'-' && uuid::Uuid::try_parse(uuid).is_ok();
    (matches && owner.eq_ignore_ascii_case(&thread_segment(thread)?)).then_some(id)
}

/// TypeScript `toSafeThreadAttachmentSegment`.
fn thread_segment(thread: &str) -> Option<String> {
    let mut segment = String::new();
    for c in thread.trim().to_lowercase().chars() {
        let kept = c.is_ascii_alphanumeric() || c == '_';
        if kept {
            segment.push(c);
        } else if !segment.ends_with('-') {
            segment.push('-');
        }
    }
    let edge = |c: char| c == '-' || c == '_';
    let segment = segment.trim_matches(edge);
    let segment = &segment[..segment.len().min(SEGMENT_CHARS)];
    Some(segment.trim_end_matches(edge).to_string()).filter(|s| !s.is_empty())
}

/// Deletes every file that is due.
fn sweep(state: &AppState) {
    let Some(db) = &state.db else { return };
    let lock = || db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Utc::now();
    let prepared = prepare(&lock(), now);
    let jobs = match prepared {
        Ok(jobs) => jobs,
        Err(error) => {
            tracing::warn!(%error, "Could not look for unused attachments");
            return;
        }
    };
    for job in jobs {
        let id = &job.attachment_id;
        let settled = match delete(&state.config.attachments_dir, id, &job.relative_path) {
            Ok(()) => lock().complete_attachment_job(id, &iso(now)),
            Err(error) => {
                if job.attempts + 1 >= MAX_ATTEMPTS {
                    tracing::error!(attachment = %id, %error, "Gave up deleting an attachment");
                }
                let wait = Duration::from_secs((1 << job.attempts.clamp(0, 12)).min(3600));
                lock().retry_attachment_job(id, &error, &iso(now + wait), &iso(now))
            }
        };
        if let Err(error) = settled {
            tracing::warn!(attachment = %id, %error, "Could not record a deleted attachment");
        }
    }
}

fn prepare(
    db: &SqliteStore,
    now: chrono::DateTime<Utc>,
) -> Result<Vec<saint_sqlite::repo_attachments::AttachmentJob>, SqliteStoreError> {
    db.release_expired_attachments(&iso(now - UPLOAD_LIMIT), &iso(now))?;
    db.forget_deleted_attachments(&iso(now - REMEMBER_DELETED))?;
    db.due_attachment_jobs(&iso(now))
}

fn delete(root: &Path, id: &str, relative: &str) -> Result<(), String> {
    let path = crate::http_native::resolve_contained_path(root, relative)
        .map_err(|_| "Managed attachment path is invalid.")?;
    let staged = root.join(".staging").join(format!("{id}.part"));
    let managed = id.strip_prefix("att_v2_").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    for file in managed.then_some(staged).into_iter().chain([path]) {
        match std::fs::remove_file(&file) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.to_string()),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::rpc::server_and_provider::tests::isolated_state;

    const NOW: &str = "2026-01-01T00:00:00.000Z";

    pub(crate) fn upload(state: &AppState, id: &str, thread: &str, expires: &str) -> std::path::PathBuf {
        let relative = format!("objects/aa/{id}.txt");
        let file = state.config.attachments_dir.join(&relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "x").unwrap();
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.reserve_managed_attachment(
            id,
            thread,
            "session",
            "local",
            "file",
            "a.txt",
            "text/plain",
            1,
            &relative,
            expires,
        )
        .unwrap();
        db.finalize_managed_attachment(id, 1, &"0".repeat(64), expires)
            .unwrap();
        file
    }

    fn message(state: &AppState, thread: &str, id: &str, attachment: &str) {
        let shown = format!(r#"[{{"id":"{attachment}"}}]"#);
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.upsert_thread_message_full(
            thread,
            id,
            None,
            "user",
            "hi",
            false,
            Some(&shown),
            None,
            None,
            "native",
            None,
            None,
            NOW,
            NOW,
        )
        .unwrap();
    }

    fn claim(state: &AppState, ids: &[&str]) {
        let ids: Vec<String> = ids.iter().map(ToString::to_string).collect();
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.claim_managed_attachments(&ids, "c", "m").unwrap();
    }

    pub(crate) fn state_of(state: &AppState, id: &str) -> String {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.get_managed_attachment(id).unwrap().unwrap().state
    }

    #[tokio::test]
    async fn files_go_with_their_messages_and_threads() {
        let (state, tmp) = isolated_state();
        let far = "2099-01-01T00:00:00.000Z";
        let id = |n: char| format!("att_v2_{}", n.to_string().repeat(32));
        let (sent, edited, shared, unsent, lost, fresh) =
            (id('1'), id('2'), id('3'), id('4'), id('5'), id('6'));
        let files: Vec<_> = [&sent, &edited, &shared, &fresh]
            .map(|id| upload(&state, id, "T 1", far))
            .into();
        let expired = upload(&state, &unsent, "T 1", NOW);
        // Sent, but an older version never recorded it.
        let kept = upload(&state, &lost, "T 1", NOW);
        message(&state, "T 1", "m1", &sent);
        message(&state, "T 1", "m2", &lost);
        message(&state, "fork", "m3", &shared);
        claim(&state, &[&sent, &edited, &shared]);
        let old = |thread: &str| {
            let name = format!("{thread}-00000000-0000-4000-8000-000000000001.png");
            let file = state.config.attachments_dir.join(name);
            std::fs::write(&file, "x").unwrap();
            file
        };
        let (own, other) = (old("t-1"), old("t-1-2"));

        sweep(&state);
        assert!(!expired.exists() && kept.exists());
        assert_eq!(state_of(&state, &unsent), "deleted");

        release_now(&state, "T 1", Release::Unused).unwrap();
        sweep(&state);
        assert_eq!(
            files.iter().map(|f| f.exists()).collect::<Vec<_>>(),
            [true, false, true, true]
        );
        assert!(!own.exists() && other.exists());

        release_now(&state, "T 1", Release::All).unwrap();
        sweep(&state);
        assert_eq!(
            files.iter().map(|f| f.exists()).collect::<Vec<_>>(),
            [false, false, true, false]
        );
        assert!(!kept.exists() && other.exists());
        assert_eq!(state_of(&state, &shared), "claimed");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_deleted_is_tried_again_later() {
        let (state, tmp) = isolated_state();
        let id = format!("att_v2_{}", "a".repeat(32));
        let file = upload(&state, &id, "t", NOW);
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        sweep(&state);
        assert_eq!(state_of(&state, &id), "deleting");
        let db = state.db.as_ref().unwrap().lock().unwrap();
        assert!(db.due_attachment_jobs(&iso(Utc::now())).unwrap().is_empty());
        let later = iso(Utc::now() + Duration::from_secs(5));
        assert_eq!(db.due_attachment_jobs(&later).unwrap()[0].attempts, 1);
        drop(db);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn thread_names_become_file_prefixes_like_typescript() {
        assert_eq!(
            thread_segment(" Thread:A//b_ ").as_deref(),
            Some("thread-a-b")
        );
        assert_eq!(thread_segment("::"), None);
        assert_eq!(thread_segment(&"a".repeat(90)).unwrap().len(), 80);
    }
}
