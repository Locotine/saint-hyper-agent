//! One server for each database.
//!
//! A starting server settles what the one before it left open. While that one still runs, this
//! would end its live turns.

use std::{
    fs::{File, OpenOptions, TryLockError},
    path::Path,
    time::{Duration, Instant},
};

/// Locks the database for this process, and waits up to `limit` for a server that is ending.
/// The system releases the lock with the returned file, also when the process is killed.
// The dependencies already need a newer Rust than the workspace names.
#[allow(clippy::incompatible_msrv)]
pub async fn acquire(db_path: &Path, limit: Duration) -> Result<File, String> {
    let path = db_path.with_extension("lock");
    let unusable = |error: std::io::Error| format!("Could not lock {}: {error}", path.display());
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(unusable)?;
    }
    let mut options = OpenOptions::new();
    let file = options.create(true).truncate(false).write(true).open(&path);
    let file = file.map_err(unusable)?;
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if started.elapsed() < limit => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(TryLockError::WouldBlock) => {
                return Err(format!(
                    "Another Saint server already uses {}. Close it, or choose another data \
                     folder with --home-dir.",
                    db_path.display()
                ))
            }
            // Some network file systems have no locks. Saint worked there before.
            Err(TryLockError::Error(error)) => {
                tracing::warn!(%error, "Could not lock the database for this server");
                return Ok(file);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_database_has_one_server_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("userdata/state.sqlite");
        let first = acquire(&db, Duration::ZERO).await.unwrap();
        let refused = acquire(&db, Duration::from_millis(150)).await.unwrap_err();
        assert!(refused.contains("--home-dir"), "{refused}");

        let ending = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(first);
        });
        acquire(&db, Duration::from_secs(5)).await.unwrap();
        ending.await.unwrap();
    }
}
