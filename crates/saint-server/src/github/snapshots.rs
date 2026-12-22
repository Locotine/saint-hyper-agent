//! The last answer for every repository list, and when GitHub may be asked again: a short time
//! during which every caller shares it, a free probe before reading it anew, a stop while the
//! budget is nearly spent, and longer and longer waits for a repository that fails. The last
//! good answer is kept, so a failing repository still shows its rows with a warning
//! (TypeScript `githubInboxSnapshotStore.ts`).
use super::{
    cache::Cache,
    cli::{now_ms, Cli, GhError, Reason, RATE_LIMIT_PAUSE_MS},
    inbox_reads::{Involvement, Listing, Probe, RateLimit, Snapshot},
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};

/// Just under the client's five-minute poll, so each poll reads anew and the rest share it.
pub(super) const FRESH_MS: i64 = 4 * 60_000;
/// Some fields change without GitHub touching an item's `updated_at`, so probes alone do not
/// keep an answer longer than this.
const PROBED_MS: i64 = 30 * 60_000;
/// Reads stop while fewer GraphQL points than this are left.
const BUDGET_FLOOR: i64 = 200;
/// A refresh this soon after a full read reuses it.
const REFRESH_COOLDOWN_MS: i64 = 10_000;
const MAX_SNAPSHOTS: usize = 512;

#[derive(Clone)]
pub(super) struct Entry {
    pub snapshot: Snapshot,
    /// ETag of the probe made just before the read.
    etag: Option<String>,
    pub fetched_at: i64,
    /// When a read or a probe last confirmed it.
    validated_at: i64,
    /// The search failed, so only the lists are here. Read again after the usual wait.
    involvement_error: Option<GhError>,
}

/// A repository's rows, and why they are old or missing.
pub(super) struct Load {
    pub entry: Option<Entry>,
    pub stale: Option<Stale>,
}

pub(super) struct Stale {
    pub error: GhError,
    pub retry_at: Option<i64>,
}

struct Failed {
    count: u32,
    retry_at: i64,
    error: GhError,
}

#[derive(Default)]
struct Known {
    entries: HashMap<String, Entry>,
    /// Raised when a list is dropped, so a read that began earlier cannot store its answer.
    generations: HashMap<String, u64>,
    read_in_full: HashSet<String>,
    failures: HashMap<String, Failed>,
    rate_limit: Option<RateLimit>,
    paused_until: i64,
}

pub(super) struct Snapshots {
    known: Mutex<Known>,
    in_flight: Cache<Entry>,
}

impl Default for Snapshots {
    fn default() -> Self {
        Self {
            known: Mutex::default(),
            in_flight: Cache::new(MAX_SNAPSHOTS, Duration::ZERO),
        }
    }
}

/// 30 s after the first failure, twice as long after each next one, at most 10 minutes.
fn backoff_ms(failures: u32) -> i64 {
    (30_000 << failures.saturating_sub(1).min(16)).min(10 * 60_000)
}

fn key(from: &Listing<'_>) -> String {
    let repository = from.repository.to_lowercase();
    format!("{repository}\0{}\0{}", from.state, from.sort)
}

/// Adds what involves the viewer to the lists. Numbers are unique across both kinds.
fn merged(mut lists: Snapshot, involvement: Involvement) -> Snapshot {
    let present: HashSet<i64> = lists.items.iter().map(|item| item.number).collect();
    let more = involvement.items.into_iter();
    lists
        .items
        .extend(more.filter(|item| !present.contains(&item.number)));
    lists.involved = involvement.numbers;
    lists.rate_limit = match (lists.rate_limit, involvement.rate_limit) {
        (Some(left), Some(right)) if right.remaining < left.remaining => Some(right),
        (left, right) => left.or(right),
    };
    lists
}

impl Known {
    fn generation(&self, key: &str) -> u64 {
        self.generations.get(key).copied().unwrap_or(0)
    }

    fn store(&mut self, key: &str, generation: u64, entry: &Entry) {
        if self.generation(key) != generation {
            return;
        }
        self.entries.insert(key.to_owned(), entry.clone());
        self.read_in_full.remove(key);
        if self.entries.len() > MAX_SNAPSHOTS {
            let oldest = self.entries.iter().min_by_key(|(_, it)| it.validated_at);
            if let Some(oldest) = oldest.map(|(key, _)| key.clone()) {
                self.entries.remove(&oldest);
            }
        }
    }

    fn note_budget(&mut self, snapshot: &Snapshot) {
        let Some(limit) = &snapshot.rate_limit else {
            return;
        };
        if limit.remaining < BUDGET_FLOOR {
            self.paused_until = self.paused_until.max(limit.reset_at);
        }
        self.rate_limit = Some(limit.clone());
    }

    /// GitHub gives no reset time with a secondary limit; a short wait is the safe guess then.
    fn pause(&mut self, now: i64) -> i64 {
        let known = self
            .rate_limit
            .as_ref()
            .filter(|limit| limit.reset_at > now && limit.remaining < BUDGET_FLOOR);
        let until = known.map_or(now + RATE_LIMIT_PAUSE_MS, |limit| limit.reset_at);
        self.paused_until = self.paused_until.max(until);
        self.paused_until
    }

    fn fail(
        &mut self,
        key: &str,
        generation: u64,
        now: i64,
        entry: Option<Entry>,
        error: GhError,
    ) -> Load {
        let retry_at = if error.reason == Reason::RateLimited {
            Some(self.pause(now))
        } else if self.generation(key) != generation {
            // The list was dropped meanwhile; this failure says nothing about its next read.
            None
        } else {
            let count = self.failures.get(key).map_or(0, |failed| failed.count) + 1;
            let retry_at = now + backoff_ms(count);
            let error = error.clone();
            let failed = Failed {
                count,
                retry_at,
                error,
            };
            self.failures.insert(key.to_owned(), failed);
            Some(retry_at)
        };
        Load {
            entry,
            stale: Some(Stale { error, retry_at }),
        }
    }
}

impl Snapshots {
    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn rate_limit(&self) -> Option<RateLimit> {
        self.known().rate_limit.clone()
    }

    /// After a change the next list is read in full; the old one stays for when that fails.
    pub fn invalidate(&self, repository: &str) {
        for state in ["open", "closed"] {
            for sort in ["created", "updated"] {
                let key = key(&Listing {
                    cwd: "",
                    repository,
                    state,
                    sort,
                });
                let mut known = self.known();
                *known.generations.entry(key.clone()).or_default() += 1;
                known.read_in_full.insert(key.clone());
                self.in_flight.invalidate(&key);
            }
        }
    }

    async fn read(
        &self,
        cli: &Cli,
        from: Listing<'_>,
        key: &str,
        generation: u64,
        skip_probe: bool,
    ) -> Result<Entry, GhError> {
        let (previous, in_full) = {
            let known = self.known();
            let previous = known.entries.get(key).cloned();
            (previous, known.read_in_full.contains(key))
        };
        let started = now_ms();
        let etag = previous
            .as_ref()
            .filter(|old| !skip_probe && !in_full && started - old.fetched_at < PROBED_MS)
            .and_then(|old| old.etag.clone());
        let etag = match cli.read(cli.probe(from, etag.as_deref())).await {
            Ok(Probe::Unchanged) => {
                if let Some(mut kept) = previous {
                    kept.validated_at = now_ms();
                    self.known().store(key, generation, &kept);
                    return Ok(kept);
                }
                None
            }
            Ok(Probe::Changed(etag)) => etag,
            Err(error) if error.reason == Reason::RateLimited || error.is_global() => {
                return Err(error)
            }
            // The probe only saves work; without it (issues can be turned off) read in full.
            Err(_) => None,
        };
        let involvement = async {
            match cli.read(cli.inbox_involvement(from)).await {
                Ok(found) => Ok((found, None)),
                Err(error) if error.is_global() => Err(error),
                Err(error) => {
                    let summary = summary(&error);
                    let error = GhError {
                        operation: "listRepositoryInboxInvolvement",
                        detail: format!("Older items involving you could not be loaded: {summary}"),
                        reason: error.reason,
                    };
                    Ok((Involvement::default(), Some(error)))
                }
            }
        };
        let (lists, (involvement, involvement_error)) =
            tokio::try_join!(cli.read(cli.inbox_lists(from)), involvement)?;
        let snapshot = merged(lists, involvement);
        let now = now_ms();
        let entry = Entry {
            snapshot,
            // Without an ETag the next read is a full one, which tries the search again.
            etag: etag.filter(|_| involvement_error.is_none()),
            fetched_at: now,
            validated_at: now,
            involvement_error,
        };
        let mut known = self.known();
        known.note_budget(&entry.snapshot);
        known.store(key, generation, &entry);
        Ok(entry)
    }

    /// Fails only when `gh` is not set up; anything else is a stale answer, so one repository
    /// cannot hide the others.
    pub async fn load(&self, cli: &Cli, from: Listing<'_>, refresh: bool) -> Result<Load, GhError> {
        let key = key(&from);
        let now = now_ms();
        let (refresh, generation) = {
            let mut known = self.known();
            let in_full = known.read_in_full.contains(&key);
            let existing = known.entries.get(&key).cloned();
            let whole = existing
                .as_ref()
                .filter(|entry| !in_full && entry.involvement_error.is_none());
            let refresh =
                refresh && !whole.is_some_and(|it| now - it.fetched_at < REFRESH_COOLDOWN_MS);
            if refresh {
                *known.generations.entry(key.clone()).or_default() += 1;
                known.failures.remove(&key);
                self.in_flight.invalidate(&key);
            } else {
                if whole.is_some_and(|it| now - it.validated_at < FRESH_MS) {
                    return Ok(Load {
                        entry: existing,
                        stale: None,
                    });
                }
                let failed = known.failures.get(&key);
                if let Some(failed) = failed.filter(|failed| failed.retry_at > now) {
                    return Ok(Load {
                        entry: existing,
                        stale: Some(Stale {
                            error: failed.error.clone(),
                            retry_at: Some(failed.retry_at),
                        }),
                    });
                }
            }
            // A refresh does not override GitHub's budget.
            if known.paused_until > now {
                return Ok(Load {
                    entry: existing,
                    stale: Some(Stale {
                        error: GhError {
                            operation: "listRepositoryInbox",
                            detail:
                                "GitHub rate limit is nearly exhausted; waiting for it to reset."
                                    .into(),
                            reason: Reason::RateLimited,
                        },
                        retry_at: Some(known.paused_until),
                    }),
                });
            }
            (refresh, known.generation(&key))
        };
        let read = self.read(cli, from, &key, generation, refresh);
        let done = self.in_flight.get(&key, read).await;
        let now = now_ms();
        let mut known = self.known();
        match done {
            Ok(entry) => match entry.involvement_error.clone() {
                Some(error) => Ok(known.fail(&key, generation, now, Some(entry), error)),
                None => {
                    if known.generation(&key) == generation {
                        known.failures.remove(&key);
                    }
                    Ok(Load {
                        entry: Some(entry),
                        stale: None,
                    })
                }
            },
            Err(error) if error.is_global() => Err(error),
            Err(error) => {
                let entry = known.entries.get(&key).cloned();
                Ok(known.fail(&key, generation, now, entry, error))
            }
        }
    }
}

/// A short reason for the user. The raw text begins with the whole `gh` command line.
pub(super) fn summary(error: &GhError) -> String {
    if error.reason == Reason::RateLimited {
        return "GitHub rate limit reached.".into();
    }
    if error.is_global() {
        return error.detail.clone();
    }
    static TAIL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let tail = TAIL.get_or_init(|| {
        regex::Regex::new(r"(?s)(?:failed \(code=[^)]*\)|timed out)\.\s*(.+)$")
            .expect("the pattern is valid")
    });
    let said = tail
        .captures(&error.detail)
        .and_then(|found| found.get(1))
        .map_or(error.detail.as_str(), |found| found.as_str());
    let said = match said.get(..3) {
        Some(prefix) if prefix.eq_ignore_ascii_case("gh:") => &said[3..],
        _ => said,
    };
    let line = said.trim().lines().next().unwrap_or("").trim();
    match line.chars().count() {
        0 => "GitHub request failed.".into(),
        1..=300 => line.to_owned(),
        _ => format!("{}...", line.chars().take(297).collect::<String>()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_told_without_the_command_line() {
        let run = "gh api graphql -f query={ rateLimit } failed (code=1, signal=null). gh: Could not resolve\nmore";
        assert_eq!(summary(&GhError::of_run(run)), "Could not resolve");
        assert_eq!(
            summary(&GhError::of_run("gh api timed out.")),
            "GitHub CLI command failed: gh api timed out."
        );
        assert_eq!(
            summary(&GhError::of_run("HTTP 429")),
            "GitHub rate limit reached."
        );
    }

    #[test]
    fn waits_double_up_to_ten_minutes() {
        assert_eq!(
            [1, 2, 3, 6, 90].map(backoff_ms),
            [30_000, 60_000, 120_000, 600_000, 600_000]
        );
    }
}
