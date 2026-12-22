//! One user of a folder at a time, across the whole server.
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, PoisonError, Weak},
};
use tokio::sync::{Mutex as Lock, OwnedMutexGuard};

pub(crate) async fn lock_path(path: PathBuf) -> OwnedMutexGuard<()> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Lock<()>>>>> = OnceLock::new();
    let lock = {
        let mut locks = LOCKS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        locks.retain(|_, lock| lock.strong_count() > 0);
        let held = locks.get(&path).and_then(Weak::upgrade);
        held.unwrap_or_else(|| {
            let lock = Arc::new(Lock::new(()));
            locks.insert(path, Arc::downgrade(&lock));
            lock
        })
    };
    lock.lock_owned().await
}
