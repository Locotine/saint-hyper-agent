//! A small cache whose callers share one load per key (TypeScript `KeyedSingleFlightCache`).
use super::cli::GhError;
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::OnceCell;

struct Loaded<T> {
    value: Result<T, GhError>,
    at: Instant,
}
type Slot<T> = Arc<OnceCell<Loaded<T>>>;

pub(super) struct Cache<T> {
    slots: Mutex<HashMap<String, Slot<T>>>,
    max: usize,
    ttl: Duration,
}

impl<T: Clone> Cache<T> {
    pub fn new(max: usize, ttl: Duration) -> Self {
        Self {
            slots: Mutex::default(),
            max,
            ttl,
        }
    }

    fn slots(&self) -> std::sync::MutexGuard<'_, HashMap<String, Slot<T>>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The value of `key`, loaded at most once at a time. A failure is shared by the callers
    /// waiting for it and then forgotten. Work that was invalidated meanwhile still answers
    /// its own callers and is not kept.
    pub async fn get(
        &self,
        key: &str,
        load: impl Future<Output = Result<T, GhError>>,
    ) -> Result<T, GhError> {
        let slot = {
            let mut slots = self.slots();
            slots.retain(|_, slot| match slot.get() {
                Some(loaded) => loaded.at.elapsed() < self.ttl,
                None => true,
            });
            if !slots.contains_key(key) && slots.len() >= self.max {
                let oldest = slots
                    .iter()
                    .filter_map(|(key, slot)| Some((slot.get()?.at, key.clone())))
                    .min();
                if let Some((_, oldest)) = oldest {
                    slots.remove(&oldest);
                }
            }
            slots.entry(key.to_owned()).or_default().clone()
        };
        let loaded = slot
            .get_or_init(|| async {
                Loaded {
                    value: load.await,
                    at: Instant::now(),
                }
            })
            .await;
        if loaded.value.is_err() || self.ttl.is_zero() {
            let mut slots = self.slots();
            if slots.get(key).is_some_and(|kept| Arc::ptr_eq(kept, &slot)) {
                slots.remove(key);
            }
        }
        loaded.value.clone()
    }

    pub fn invalidate(&self, key: &str) {
        self.slots().remove(key);
    }

    pub fn invalidate_prefix(&self, prefix: &str) {
        self.slots().retain(|key, _| !key.starts_with(prefix));
    }
}
