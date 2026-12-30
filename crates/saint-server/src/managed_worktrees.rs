//! Retention for Saint-managed worktrees (TypeScript `managedWorktrees.ts`).
//!
//! Worktrees under `worktrees_dir` whose thread was deleted, and archived ones beyond the
//! 15 most recently archived, are snapshotted into `worktree-snapshots/` and then removed.
//! The daily thread retention also removes archived ones nobody used for seven days, and keeps
//! their branch. Dirty worktrees, active owners and worktrees no thread records are always
//! kept. Snapshots expire after 30 days. A chat that is used again gets its worktree back.
//!
//! Deviation: TypeScript keeps snapshots in `~/worktree-snapshots`, shared by every Saint
//! install of the user. Rust keeps them in the app's own data home, so installs with separate data homes never
//! expire or discard each other's snapshots.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use saint_sqlite::repo_client_ownership::ManagedWorktreeThreadRow;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::AppState;

/// TypeScript `MANAGED_WORKTREE_RETENTION_COUNT`.
pub(crate) const RETENTION_COUNT: usize = 15;
/// TypeScript `MANAGED_WORKTREE_SNAPSHOT_RETENTION_MS`.
const SNAPSHOT_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const SNAPSHOT_MANIFEST_FILENAME: &str = "snapshot.json";

/// TypeScript `WORKTREE_BRANCH_PREFIX`.
const WORKTREE_BRANCH_PREFIX: &str = "saint";
/// TypeScript `PRE_CUTOVER_WORKTREE_NAMESPACE_HASHES`.
const PRE_CUTOVER_NAMESPACE_HASHES: [u64; 2] = [0x8559_131d_2c06_2cf0, 0xd53b_4ab9_5395_e345];

/// Stands in for TypeScript `GitCore.withMutation`: one retention pass at a time.
static PRUNE_LOCK: Mutex<()> = Mutex::new(());

/// TypeScript `managedWorktreeSnapshotsDir`, inside the app's data home.
pub(crate) fn snapshots_dir(base_dir: &Path) -> PathBuf {
    base_dir.join("worktree-snapshots")
}

/// TypeScript `hashWorktreeNamespace` (64-bit FNV-1a over UTF-16 code units).
fn hash_namespace(value: &str) -> u64 {
    value
        .encode_utf16()
        .fold(0xcbf2_9ce4_8422_2325, |hash, unit| {
            (hash ^ u64::from(unit)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// TypeScript `isTemporaryWorktreeBranch`: `saint/<8 hex>` (or a pre-cutover namespace).
pub(crate) fn is_temporary_worktree_branch(branch: &str) -> bool {
    let normalized = branch.trim().to_lowercase();
    let Some((namespace, token)) = normalized.split_once('/') else {
        return false;
    };
    let namespace_ok = namespace
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && namespace
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    let token_ok = token.len() == 8 && token.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'));
    namespace_ok
        && token_ok
        && (namespace == WORKTREE_BRANCH_PREFIX
            || PRE_CUTOVER_NAMESPACE_HASHES.contains(&hash_namespace(namespace)))
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    saint_git::run_git_with_env(cwd, args, None).map_err(|e| e.to_string())
}

/// TypeScript `GitCore.removeWorktree`. With `reclaim_temporary_branch`, a temporary
/// `saint/*` branch checked out in the worktree is deleted afterwards, but only while it
/// still points at the commit seen before removal.
pub(crate) fn remove_worktree(
    cwd: &Path,
    worktree_path: &str,
    force: bool,
    reclaim_temporary_branch: bool,
) -> Result<(), String> {
    let temporary_branch = if reclaim_temporary_branch {
        let path = Path::new(worktree_path);
        git(path, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .ok()
            .map(|branch| branch.trim().to_string())
            .filter(|branch| !branch.is_empty() && is_temporary_worktree_branch(branch))
            .and_then(|branch| {
                let head = git(
                    path,
                    &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
                )
                .ok()?;
                Some((branch, head.trim().to_string()))
            })
    } else {
        None
    };
    saint_git::git_remove_worktree(cwd, worktree_path, force).map_err(|e| {
        let flag = if force { " --force" } else { "" };
        format!(
            "git worktree remove{flag} {worktree_path} failed (cwd: {}): {e}",
            cwd.display()
        )
    })?;
    // Stale `.git/worktrees/<name>` metadata must not pin branches. The removal succeeded.
    if let Err(err) = git(cwd, &["worktree", "prune"]) {
        tracing::warn!(cwd = %cwd.display(), path = worktree_path, %err, "worktree removal could not prune stale worktree metadata");
    }
    if let Some((branch, head)) = temporary_branch {
        if let Err(err) = git(
            cwd,
            &["update-ref", "-d", &format!("refs/heads/{branch}"), &head],
        ) {
            tracing::warn!(cwd = %cwd.display(), path = worktree_path, %branch, %err, "worktree removal could not reclaim its temporary branch");
        }
    }
    Ok(())
}

/// One entry of the managed-worktree inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManagedWorktree {
    pub path: String,
    pub workspace_root: String,
}

impl ManagedWorktree {
    fn to_json(&self) -> Value {
        serde_json::json!({ "path": self.path, "workspaceRoot": self.workspace_root })
    }
}

fn inventory(worktrees_dir: &Path) -> std::io::Result<Vec<ManagedWorktree>> {
    Ok(
        crate::rpc::server_and_provider::list_managed_worktrees(worktrees_dir)?
            .into_iter()
            .filter_map(|entry| {
                Some(ManagedWorktree {
                    path: entry["path"].as_str()?.to_string(),
                    workspace_root: entry["workspaceRoot"].as_str()?.to_string(),
                })
            })
            .collect(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemovalReason {
    Deleted,
    ArchivedRetention,
    ArchivedIdle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemovalCandidate {
    pub entry: ManagedWorktree,
    pub thread_id: String,
    pub reason: RemovalReason,
}

fn thread_worktree_path(thread: &ManagedWorktreeThreadRow) -> Option<&str> {
    thread
        .associated_worktree_path
        .as_deref()
        .or(thread.worktree_path.as_deref())
}

/// The canonical form the inventory scan reports, or the absolute path when it is missing.
fn canonical_path(path: &str) -> String {
    match std::fs::canonicalize(path) {
        Ok(real) => saint_providers::skills_catalog::display_path(real)
            .to_string_lossy()
            .into_owned(),
        Err(_) => std::path::absolute(path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_string()),
    }
}

/// TypeScript `canonicalizeThreadWorktreePaths`.
fn canonicalize_thread_paths(threads: &[ManagedWorktreeThreadRow]) -> HashMap<String, String> {
    let mut canonical = HashMap::new();
    for thread in threads {
        if let Some(recorded) = thread_worktree_path(thread) {
            canonical
                .entry(recorded.to_string())
                .or_insert_with(|| canonical_path(recorded));
        }
    }
    canonical
}

/// TypeScript `classifyManagedWorktreeRemovalCandidates`: deleted owners' worktrees, then
/// archived ones past the retention window. Active owners and unowned inventory are kept.
/// With `idle_cutoff_ms`, archived ones whose owners were all last used before it go too.
pub(crate) fn classify_removal_candidates(
    inventory: &[ManagedWorktree],
    threads: &[ManagedWorktreeThreadRow],
    canonical_by_recorded: &HashMap<String, String>,
    idle_cutoff_ms: Option<i64>,
) -> Vec<RemovalCandidate> {
    let canonical = |thread: &ManagedWorktreeThreadRow| {
        thread_worktree_path(thread).and_then(|p| canonical_by_recorded.get(p).cloned())
    };
    let by_path: HashMap<&str, &ManagedWorktree> =
        inventory.iter().map(|e| (e.path.as_str(), e)).collect();
    let active: HashSet<String> = threads
        .iter()
        .filter(|t| t.deleted_at.is_none() && t.archived_at.is_none())
        .filter_map(canonical)
        .collect();

    let mut candidates = Vec::new();
    let mut seen_deleted = HashSet::new();
    for thread in threads.iter().filter(|t| t.deleted_at.is_some()) {
        let Some(path) = canonical(thread) else {
            continue;
        };
        if active.contains(&path) || seen_deleted.contains(&path) {
            continue;
        }
        let Some(entry) = by_path.get(path.as_str()) else {
            continue;
        };
        seen_deleted.insert(path);
        candidates.push(RemovalCandidate {
            entry: (*entry).clone(),
            thread_id: thread.id.clone(),
            reason: RemovalReason::Deleted,
        });
    }

    let mut archived: Vec<(&ManagedWorktreeThreadRow, &ManagedWorktree)> = threads
        .iter()
        .filter(|t| t.deleted_at.is_none() && t.archived_at.is_some())
        .filter_map(|t| Some((t, *by_path.get(canonical(t)?.as_str())?)))
        .filter(|(_, e)| !active.contains(&e.path) && !seen_deleted.contains(&e.path))
        .collect();
    archived.sort_by(|a, b| b.0.archived_at.cmp(&a.0.archived_at));
    let used_since_cutoff: HashSet<String> = archived
        .iter()
        .filter(|(thread, _)| {
            let last_used = thread
                .last_activity_at
                .as_deref()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.timestamp_millis());
            !matches!((last_used, idle_cutoff_ms), (Some(at), Some(cutoff)) if at <= cutoff)
        })
        .map(|(_, entry)| entry.path.clone())
        .collect();
    let mut seen_archived = HashSet::new();
    archived.retain(|(_, e)| seen_archived.insert(e.path.clone()));
    candidates.extend(
        archived
            .into_iter()
            .enumerate()
            .filter_map(|(index, (thread, entry))| {
                let reason = if index >= RETENTION_COUNT {
                    RemovalReason::ArchivedRetention
                } else if !used_since_cutoff.contains(&entry.path) {
                    RemovalReason::ArchivedIdle
                } else {
                    return None;
                };
                Some(RemovalCandidate {
                    entry: entry.clone(),
                    thread_id: thread.id.clone(),
                    reason,
                })
            }),
    );
    candidates
}

/// TypeScript `snapshotOutputPath`: `<thread>-<sha256(path)[..12]>`.
fn snapshot_output_path(snapshots_dir: &Path, thread_id: &str, worktree_path: &str) -> PathBuf {
    let digest = snapshot_digest(worktree_path);
    let mut segment = String::new();
    let mut in_run = false;
    for c in thread_id.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            segment.push(c);
            in_run = false;
        } else if !in_run {
            segment.push('-');
            in_run = true;
        }
    }
    let segment: String = segment.trim_matches('-').chars().take(80).collect();
    let segment = if segment.is_empty() {
        "thread"
    } else {
        &segment
    };
    snapshots_dir.join(format!("{segment}-{digest}"))
}

/// TypeScript `snapshotDigestForWorktreePath`.
fn snapshot_digest(worktree_path: &str) -> String {
    hex::encode(Sha256::digest(worktree_path.as_bytes()))[..12].to_string()
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

/// `fs.cp(..., { recursive, errorOnExist, preserveTimestamps })`.
fn copy_preserving(source: &Path, target: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(source)?;
    if target.symlink_metadata().is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} already exists", target.display()),
        ));
    }
    if meta.file_type().is_symlink() {
        let link = std::fs::read_link(source)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&link, target)?;
        #[cfg(windows)]
        {
            if source.is_dir() {
                std::os::windows::fs::symlink_dir(&link, target)?;
            } else {
                std::os::windows::fs::symlink_file(&link, target)?;
            }
        }
        return Ok(());
    }
    if meta.is_dir() {
        std::fs::create_dir_all(target)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            copy_preserving(&entry.path(), &target.join(entry.file_name()))?;
        }
        return Ok(());
    }
    std::fs::copy(source, target)?;
    if let Ok(modified) = meta.modified() {
        // A read-only file cannot be opened for this, and its content matters more than its time.
        let _ = std::fs::File::options()
            .write(true)
            .open(target)
            .and_then(|copy| copy.set_modified(modified));
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotManifest<'a> {
    source_worktree: &'a str,
    head: &'a str,
    copied_paths: &'a [String],
    created_at: String,
}

/// TypeScript `GitCore.snapshotWorktree`: the diff against HEAD, every transferable file,
/// and a manifest, staged in `<output>.tmp-XXXXXX` and renamed into place.
pub(crate) fn snapshot_worktree(cwd: &Path, output_path: &Path) -> Result<(), String> {
    let patch = git(
        cwd,
        &[
            "diff",
            "--binary",
            "--full-index",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "HEAD",
            "--",
        ],
    )?;
    let transfer_paths = crate::worktree_ownership::transfer_paths(cwd)?;
    let head = git(cwd, &["rev-parse", "--verify", "HEAD^{commit}"])?
        .trim()
        .to_string();
    let source = cwd.to_string_lossy().into_owned();
    let failed = |e: std::io::Error| format!("could not snapshot the managed worktree: {e}");
    let parent = output_path
        .parent()
        .ok_or_else(|| "snapshot path has no parent".to_string())?;
    let name = output_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let token: String = uuid::Uuid::new_v4().simple().to_string()[..6].to_string();
    let temporary = parent.join(format!("{name}.tmp-{token}"));
    std::fs::create_dir(&temporary).map_err(failed)?;
    let staged = (|| -> std::io::Result<()> {
        set_mode(&temporary, 0o700)?;
        let patch_path = temporary.join("changes.patch");
        std::fs::write(&patch_path, patch.as_bytes())?;
        set_mode(&patch_path, 0o600)?;
        let files_root = temporary.join("files");
        for relative in &transfer_paths {
            let target = files_root.join(relative);
            if let Some(dir) = target.parent() {
                std::fs::create_dir_all(dir)?;
            }
            copy_preserving(&cwd.join(relative), &target)?;
        }
        let manifest = SnapshotManifest {
            source_worktree: &source,
            head: &head,
            copied_paths: &transfer_paths,
            created_at: crate::rpc::features::now_iso(),
        };
        let manifest_path = temporary.join(SNAPSHOT_MANIFEST_FILENAME);
        std::fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&manifest).map_err(std::io::Error::other)?,
        )?;
        set_mode(&manifest_path, 0o600)?;
        if output_path.symlink_metadata().is_ok() {
            std::fs::remove_dir_all(output_path)?;
        }
        std::fs::rename(&temporary, output_path)
    })();
    let _ = std::fs::remove_dir_all(&temporary);
    staged.map_err(failed)
}

/// Removes `path` as TypeScript `canonicalizeRemovedPath` sees it: through its parent.
fn canonicalize_removed(path: &Path) -> PathBuf {
    let resolved = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    std::fs::canonicalize(&resolved)
        .or_else(|_| {
            let parent = resolved.parent().ok_or(std::io::ErrorKind::NotFound)?;
            let name = resolved.file_name().ok_or(std::io::ErrorKind::NotFound)?;
            std::fs::canonicalize(parent).map(|p| p.join(name))
        })
        .unwrap_or(resolved)
}

/// TypeScript `discardEmptyManagedWorktreeParent`: drop `<worktrees_dir>/<repo>` once empty.
pub(crate) fn discard_empty_parent(worktrees_dir: &Path, worktree_path: &Path) {
    let Some(parent) = worktree_path.parent() else {
        return;
    };
    let Some(grandparent) = parent.parent() else {
        return;
    };
    if canonicalize_removed(grandparent) != canonicalize_removed(worktrees_dir) {
        return;
    }
    match std::fs::read_dir(parent) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            tracing::warn!(worktree = %worktree_path.display(), %err, "managed worktree cleanup could not remove its empty parent folder");
            return;
        }
    }
    // `remove_dir` refuses a non-empty directory, so a worktree created since is kept.
    if let Err(err) = std::fs::remove_dir(parent) {
        tracing::warn!(worktree = %worktree_path.display(), %err, "managed worktree cleanup could not remove its empty parent folder");
    }
}

/// TypeScript `isManagedWorktreePathCanonical`: strictly inside the managed directory, with
/// aliases resolved (a removed path through the nearest folder that is still there: its own
/// parent goes with it).
pub(crate) fn is_managed_worktree_path(worktrees_dir: &Path, worktree_path: &Path) -> bool {
    use crate::client_access::{canonicalize_path, is_path_within};
    if !worktrees_dir.is_dir() {
        return false;
    }
    let root = canonicalize_path(worktrees_dir);
    let target = canonicalize_path(worktree_path);
    is_path_within(&root, &target) && !is_path_within(&target, &root)
}

/// TypeScript `archivedWorktreeHasNoOtherOwners`: only `thread_id` records the worktree.
fn archived_worktree_has_no_other_owners(
    worktree_path: &Path,
    thread_id: &str,
    threads: &[ManagedWorktreeThreadRow],
) -> Result<bool, String> {
    let target = std::fs::canonicalize(worktree_path).map_err(|e| e.to_string())?;
    let mut owned = false;
    for thread in threads {
        for recorded in [&thread.worktree_path, &thread.associated_worktree_path]
            .into_iter()
            .flatten()
        {
            if canonicalize_removed(Path::new(recorded)) != target {
                continue;
            }
            if thread.id != thread_id {
                return Ok(false);
            }
            owned = true;
        }
    }
    Ok(owned)
}

/// TypeScript `discardManagedWorktreeResidue`: after an explicit removal, the recovery
/// snapshots taken for that path and its empty parent folder. Never fails.
pub(crate) fn discard_residue(worktrees_dir: &Path, snapshots_dir: &Path, worktree_path: &Path) {
    let raw = worktree_path.to_string_lossy().into_owned();
    let forms: HashSet<String> = [
        raw.clone(),
        std::path::absolute(worktree_path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| raw.clone()),
        canonicalize_removed(worktree_path)
            .to_string_lossy()
            .into_owned(),
    ]
    .into_iter()
    .collect();
    let suffixes: Vec<String> = forms
        .iter()
        .map(|form| format!("-{}", snapshot_digest(form)))
        .collect();
    let entries = match std::fs::read_dir(snapshots_dir) {
        Ok(entries) => entries.flatten().collect::<Vec<_>>(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(err) => {
            tracing::warn!(worktree = %raw, %err, "managed worktree cleanup could not discard recovery snapshots");
            Vec::new()
        }
    };
    for entry in entries {
        if !entry
            .file_type()
            .is_ok_and(|t| t.is_dir() && !t.is_symlink())
        {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let matches = suffixes.iter().any(|suffix| {
            name.ends_with(suffix.as_str()) || name.contains(&format!("{suffix}.tmp-"))
        }) || std::fs::read_to_string(entry.path().join(SNAPSHOT_MANIFEST_FILENAME))
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|manifest| manifest["sourceWorktree"].as_str().map(str::to_string))
            .is_some_and(|source| {
                forms.contains(&source)
                    || forms.contains(
                        &canonicalize_removed(Path::new(&source))
                            .to_string_lossy()
                            .into_owned(),
                    )
            });
        if matches {
            if let Err(err) = std::fs::remove_dir_all(entry.path()) {
                tracing::warn!(worktree = %raw, %err, "managed worktree cleanup could not discard recovery snapshots");
            }
        }
    }
    discard_empty_parent(worktrees_dir, worktree_path);
}

/// The archive the web's "delete worktree on archive" cleanup names.
struct ArchiveCleanup {
    thread_id: String,
    archived_at: String,
}

const ARCHIVE_CLEANUP_UNSAFE: &str = "Archive cleanup is no longer safe for this task.";

/// What the archive cleanup reads from the database.
struct ArchiveState {
    /// `archivedAt` of the named `thread.archived` event.
    event_archived_at: Option<String>,
    /// The thread's current `archived_at`.
    archived_at: Option<String>,
    session_status: Option<String>,
}

fn archive_state(state: &AppState, thread_id: &str, sequence: i64) -> Result<ArchiveState, String> {
    let db = state.db.as_ref().ok_or("Database unavailable")?;
    let guard = db.lock().map_err(|_| "Database lock poisoned")?;
    let sql = |e: saint_sqlite::SqliteStoreError| e.to_string();
    Ok(ArchiveState {
        event_archived_at: guard
            .thread_archive_event_at(thread_id, sequence)
            .map_err(sql)?,
        archived_at: guard.live_thread_archived_at(thread_id).map_err(sql)?,
        session_status: guard.get_thread_session_status(thread_id).map_err(sql)?,
    })
}

/// TypeScript `validateArchiveWorktreeRemoval`, first half: the archive event at the given
/// sequence is still the thread's current archive and nothing runs in the thread.
///
/// Deviation: TypeScript also requires the session to be `stopped`. Rust runs a provider
/// process per turn, so a settled session (`ready`, `interrupted`, `error`) holds nothing
/// open in the worktree; only a running or starting turn blocks the cleanup.
async fn check_archive_cleanup(
    state: &AppState,
    cleanup: &Value,
) -> Result<ArchiveCleanup, String> {
    let thread_id = cleanup["threadId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or(ARCHIVE_CLEANUP_UNSAFE)?;
    let sequence = cleanup["archiveSequence"]
        .as_i64()
        .ok_or(ARCHIVE_CLEANUP_UNSAFE)?;
    let ArchiveState {
        event_archived_at,
        archived_at,
        session_status: session,
    } = archive_state(state, thread_id, sequence)?;
    let running = crate::rpc::server_and_provider::running_threads(state)
        .await
        .contains(thread_id);
    match event_archived_at {
        Some(at)
            if archived_at.as_deref() == Some(at.as_str())
                && !running
                && !matches!(session.as_deref(), Some("running" | "starting")) =>
        {
            Ok(ArchiveCleanup {
                thread_id: thread_id.to_string(),
                archived_at: at,
            })
        }
        _ => Err(ARCHIVE_CLEANUP_UNSAFE.into()),
    }
}

/// TypeScript `validateArchiveWorktreeRemoval`, second half, run under the retention lock.
fn check_archive_worktree(
    state: &AppState,
    cleanup: &ArchiveCleanup,
    worktree_path: &Path,
) -> Result<(), String> {
    if !is_managed_worktree_path(&state.config.worktrees_dir, worktree_path) {
        return Err("Archive cleanup only removes managed worktrees.".into());
    }
    // A detached HEAD may hold commits no branch reaches: never drop them automatically.
    if checked_out_branch(worktree_path).is_none() {
        return Err("Archive cleanup kept a worktree without a branch.".into());
    }
    let owners = {
        let db = state.db.as_ref().ok_or("Database unavailable")?;
        let guard = db.lock().map_err(|_| "Database lock poisoned")?;
        guard
            .list_managed_worktree_threads()
            .map_err(|e| e.to_string())?
    };
    if !archived_worktree_has_no_other_owners(worktree_path, &cleanup.thread_id, &owners)? {
        return Err("Another task still refers to this worktree.".into());
    }
    // The archive's terminal cleanup may not have run yet. Close only sessions opened
    // before this archive, keeping one a restore opened since.
    crate::thread_lifecycle::close_terminals_opened_before(
        state,
        &cleanup.thread_id,
        &cleanup.archived_at,
    )?;
    let archived_at = archive_state(state, &cleanup.thread_id, 0)?.archived_at;
    if archived_at.as_deref() != Some(cleanup.archived_at.as_str()) {
        return Err("The task was restored during archive cleanup.".into());
    }
    // The files `.worktreeinclude` names come back from the snapshot; nothing else ignored would.
    let path = worktree_path.to_string_lossy();
    let snapshots = snapshots_dir(&state.config.base_dir);
    std::fs::create_dir_all(&snapshots)
        .map_err(|error| format!("Could not create {}: {error}", snapshots.display()))?;
    snapshot_worktree(
        worktree_path,
        &snapshot_output_path(&snapshots, &cleanup.thread_id, &path),
    )?;
    let files = unsaved_files(worktree_path)?;
    if !files.is_empty() {
        let files = files.join(", ");
        return Err(format!(
            "Archive cleanup kept a worktree with files it would lose: {files}"
        ));
    }
    Ok(())
}

/// TypeScript `gitRemoveWorktree`. An `archiveCleanup` removal is validated first and never
/// forced or reclaims a branch; it keeps recovery snapshots. An explicit removal of a
/// managed worktree also discards its snapshots.
pub(crate) async fn remove_worktree_for_rpc(
    state: &AppState,
    cwd: &Path,
    worktree_path: &str,
    force: bool,
    reclaim_temporary_branch: bool,
    archive_cleanup: Option<&Value>,
) -> Result<(), String> {
    let cleanup = match archive_cleanup {
        Some(cleanup) => Some(check_archive_cleanup(state, cleanup).await?),
        None => None,
    };
    let path = Path::new(worktree_path);
    state.claude_processes.release_dir(path).await;
    let _serialized = PRUNE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cleanup) = &cleanup {
        check_archive_worktree(state, cleanup, path)?;
    }
    let archive = cleanup.is_some();
    let worktrees_dir = &state.config.worktrees_dir;
    let managed = is_managed_worktree_path(worktrees_dir, path);
    // Deleting a thread reclaims its managed worktree here, and the client then asks for the same.
    if !managed || path.exists() {
        remove_worktree(
            cwd,
            worktree_path,
            force && !archive,
            reclaim_temporary_branch && !archive,
        )?;
    }
    if managed {
        if archive {
            discard_empty_parent(worktrees_dir, path);
        } else {
            discard_residue(worktrees_dir, &snapshots_dir(&state.config.base_dir), path);
        }
    }
    Ok(())
}

/// The checked-out branch, `None` on a detached HEAD.
fn checked_out_branch(worktree_path: &Path) -> Option<String> {
    git(
        worktree_path,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
    )
    .ok()
    .map(|branch| branch.trim().to_string())
    .filter(|branch| !branch.is_empty())
}

/// Folders that tools fill and can fill again. Git ignores them in nearly every project, so
/// keeping a worktree for one of them would keep every worktree.
const REBUILT_FOLDERS: &[&str] = &[
    "node_modules", "target", "dist", "build", "out", "coverage", "__pycache__", "venv", ".venv",
    ".next", ".nuxt", ".turbo", ".cache", ".parcel-cache", ".svelte-kit", ".vite", ".gradle",
    ".pytest_cache", ".mypy_cache", ".ruff_cache", ".tox",
];

fn is_rebuilt_folder(name: &str) -> bool {
    let folder = name
        .strip_suffix('/')
        .and_then(|name| name.rsplit('/').next());
    folder.is_some_and(|folder| REBUILT_FOLDERS.contains(&folder))
}

/// The ignored files of `worktree` that `local` does not have the same: `git stash` leaves them
/// behind and `git worktree remove` deletes them without a word.
pub(crate) fn ignored_files_only_here(
    worktree: &Path,
    local: &Path,
) -> Result<Vec<String>, String> {
    let same = |name: &str| {
        let (here, there) = (worktree.join(name), local.join(name));
        let (Ok(a), Ok(b)) = (here.symlink_metadata(), there.symlink_metadata()) else {
            return false;
        };
        if a.is_symlink() || b.is_symlink() {
            return std::fs::read_link(&here)
                .ok()
                .is_some_and(|to| std::fs::read_link(&there).ok() == Some(to));
        }
        a.is_file()
            && b.is_file()
            && a.len() == b.len()
            && std::fs::read(&here)
                .ok()
                .is_some_and(|text| std::fs::read(&there).ok() == Some(text))
    };
    let status = git(worktree, &["status", "--porcelain=v1", "--ignored", "-z"])?;
    let mut only_here = Vec::new();
    for name in status
        .split('\0')
        .filter_map(|entry| entry.strip_prefix("!! "))
    {
        if is_rebuilt_folder(name) {
            continue;
        }
        let kept = if name.ends_with('/') {
            let args = [
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "-z",
                "--",
                name,
            ];
            git(worktree, &args)?
                .split('\0')
                .filter(|file| !file.is_empty())
                .all(same)
        } else {
            same(name)
        };
        if !kept {
            only_here.push(name.to_string());
        }
    }
    Ok(only_here)
}

/// What would be lost with the worktree: changes, and ignored files such as a local database,
/// which `git worktree remove` deletes without a word. Files `.worktreeinclude` names are in the
/// snapshot and come back with the chat.
fn unsaved_files(path: &Path) -> Result<Vec<String>, String> {
    let status = git(path, &["status", "--porcelain=v1", "--ignored", "-z"])?;
    let saved = crate::worktree_ownership::transfer_paths(path)?;
    let is_saved = |name: &str| match name.strip_suffix('/') {
        // Git names a folder it ignores as a whole; every file in it has to be saved.
        Some(_) => {
            let args = ["ls-files", "--others", "--ignored", "--exclude-standard", "-z", "--", name];
            git(path, &args).is_ok_and(|files| {
                files.split('\0').filter(|f| !f.is_empty()).all(|f| saved.iter().any(|s| s == f))
            })
        }
        None => saved.iter().any(|file| file == name),
    };
    let kept = status
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .filter(|entry| {
            let Some(name) = entry.strip_prefix("!! ") else {
                return true;
            };
            !is_rebuilt_folder(name) && !is_saved(name)
        });
    Ok(kept.map(ToString::to_string).collect())
}

/// TypeScript `removeManagedWorktreeSafely`: snapshot, refuse dirty worktrees, then remove.
/// An idle worktree keeps its branch, and stays when only its detached HEAD holds the commits.
fn remove_safely(worktrees_dir: &Path, snapshots_dir: &Path, candidate: &RemovalCandidate) -> bool {
    let entry = &candidate.entry;
    let path = Path::new(&entry.path);
    let snapshot = snapshot_output_path(snapshots_dir, &candidate.thread_id, &entry.path);
    let idle = candidate.reason == RemovalReason::ArchivedIdle;
    let result = (|| -> Result<bool, String> {
        if idle && checked_out_branch(path).is_none() {
            return Ok(false);
        }
        // Always re-snapshot right before removal: an earlier snapshot taken while the worktree
        // was dirty goes stale once the thread is restored, worked on and re-archived, and a
        // stale recovery net can orphan newer work.
        snapshot_worktree(path, &snapshot)?;
        match unsaved_files(path) {
            Ok(files) if !files.is_empty() => {
                tracing::warn!(thread_id = %candidate.thread_id, worktree = %entry.path, reason = ?candidate.reason, ?files, "managed worktree cleanup skipped a worktree with files it would lose");
                return Ok(false);
            }
            Ok(_) => {}
            // Not knowing what is there is no reason to delete it.
            Err(err) => return Err(format!("could not read what the worktree holds: {err}")),
        }
        remove_worktree(Path::new(&entry.workspace_root), &entry.path, false, !idle)?;
        // The snapshot stays as the recovery net; the per-worktree folder has nothing left.
        discard_empty_parent(worktrees_dir, path);
        Ok(true)
    })();
    result.unwrap_or_else(|err| {
        tracing::warn!(thread_id = %candidate.thread_id, worktree = %entry.path, reason = ?candidate.reason, %err, "managed worktree retention skipped an unsafe cleanup");
        false
    })
}

/// TypeScript `SNAPSHOT_STAGING_DIR_PATTERN`.
fn is_staging_dir(name: &str) -> bool {
    name.rsplit_once(".tmp-").is_some_and(|(_, token)| {
        !token.is_empty() && token.chars().all(|c| c.is_ascii_alphanumeric())
    })
}

/// TypeScript `pruneExpiredManagedWorktreeSnapshots`: snapshots older than 30 days, and
/// staging folders an interrupted snapshot left behind (by mtime). Never fails.
pub(crate) fn prune_expired_snapshots(snapshots_dir: &Path, now: SystemTime) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(snapshots_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            tracing::warn!(dir = %snapshots_dir.display(), %err, "managed worktree snapshot expiry could not scan snapshots");
            return Vec::new();
        }
    };
    let mut removed = Vec::new();
    for entry in entries.flatten() {
        if !entry
            .file_type()
            .is_ok_and(|t| t.is_dir() && !t.is_symlink())
        {
            continue;
        }
        let path = entry.path();
        let created = if is_staging_dir(&entry.file_name().to_string_lossy()) {
            entry.metadata().and_then(|m| m.modified()).ok()
        } else {
            std::fs::read_to_string(path.join(SNAPSHOT_MANIFEST_FILENAME))
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|manifest| {
                    chrono::DateTime::parse_from_rfc3339(manifest["createdAt"].as_str()?).ok()
                })
                .map(SystemTime::from)
        };
        let Some(created) = created else {
            continue;
        };
        if now.duration_since(created).unwrap_or_default() <= SNAPSHOT_RETENTION {
            continue;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => removed.push(path),
            Err(err) => {
                tracing::warn!(snapshot = %path.display(), %err, "managed worktree snapshot expiry skipped an entry");
            }
        }
    }
    removed
}

/// TypeScript `pruneArchivedManagedWorktrees`: the inventory left after removal.
/// `still_applies` is asked right before each removal, since a chat can be restored meanwhile.
pub(crate) fn prune(
    worktrees_dir: &Path,
    snapshots_dir: &Path,
    threads: &[ManagedWorktreeThreadRow],
    idle_cutoff_ms: Option<i64>,
    still_applies: impl Fn(&RemovalCandidate) -> bool,
) -> std::io::Result<Vec<ManagedWorktree>> {
    let _serialized = PRUNE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let inventory = inventory(worktrees_dir)?;
    let candidates = classify_removal_candidates(
        &inventory,
        threads,
        &canonicalize_thread_paths(threads),
        idle_cutoff_ms,
    );
    let mut removed = HashSet::new();
    if !candidates.is_empty() {
        std::fs::create_dir_all(snapshots_dir)?;
        set_mode(snapshots_dir, 0o700)?;
        for candidate in &candidates {
            if still_applies(candidate) && remove_safely(worktrees_dir, snapshots_dir, candidate) {
                removed.insert(candidate.entry.path.clone());
            }
        }
    }
    // Snapshots from earlier passes expire even when nothing was removed now.
    prune_expired_snapshots(snapshots_dir, SystemTime::now());
    Ok(inventory
        .into_iter()
        .filter(|e| !removed.contains(&e.path))
        .collect())
}

/// TypeScript `pruneProjectedArchivedManagedWorktrees`, reading soft-deleted threads too.
pub(crate) async fn prune_projected(state: &AppState) -> Result<Vec<Value>, String> {
    prune_projected_idle(state, None).await
}

/// `prune_projected`, also removing archived worktrees nobody used since `idle_cutoff_ms`.
/// Only the daily retention passes a cutoff: a chat archived just now can still be restored.
pub(crate) async fn prune_projected_idle(
    state: &AppState,
    idle_cutoff_ms: Option<i64>,
) -> Result<Vec<Value>, String> {
    let threads = {
        let db = state.db.as_ref().ok_or("Database unavailable")?;
        let guard = db.lock().map_err(|_| "Database lock poisoned")?;
        guard
            .list_managed_worktree_threads()
            .map_err(|e| e.to_string())?
    };
    let worktrees_dir = state.config.worktrees_dir.clone();
    let snapshots = snapshots_dir(&state.config.base_dir);
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        let still_applies = |candidate: &RemovalCandidate| {
            candidate.reason == RemovalReason::Deleted
                || state.db.as_ref().is_some_and(|db| {
                    db.lock().is_ok_and(|db| {
                        matches!(
                            db.live_thread_archived_at(&candidate.thread_id),
                            Ok(Some(_))
                        )
                    })
                })
        };
        prune(
            &worktrees_dir,
            &snapshots,
            &threads,
            idle_cutoff_ms,
            still_applies,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map(|kept| kept.iter().map(ManagedWorktree::to_json).collect())
    .map_err(|e| e.to_string())
}

/// The snapshot retention took of `worktree_path`, whichever owner it was filed under.
fn find_snapshot(
    worktrees_dir: &Path,
    snapshots_dir: &Path,
    worktree_path: &Path,
) -> Option<PathBuf> {
    let mut forms = vec![worktree_path.to_path_buf()];
    if let Ok(relative) = worktree_path.strip_prefix(worktrees_dir) {
        // Removal files it under the canonical path, which cannot be resolved any more.
        forms.push(Path::new(&canonical_path(&worktrees_dir.to_string_lossy())).join(relative));
    }
    let suffixes: Vec<String> = forms
        .iter()
        .map(|form| format!("-{}", snapshot_digest(&form.to_string_lossy())))
        .collect();
    std::fs::read_dir(snapshots_dir)
        .ok()?
        .flatten()
        .find(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            suffixes.iter().any(|suffix| name.ends_with(suffix))
        })
        .map(|entry| entry.path())
}

/// Copies what the snapshot kept beside the commit into the restored worktree.
fn restore_snapshot_files(snapshot: &Path, worktree_path: &Path) -> std::io::Result<()> {
    let manifest: Value = serde_json::from_str(&std::fs::read_to_string(
        snapshot.join(SNAPSHOT_MANIFEST_FILENAME),
    )?)
    .map_err(std::io::Error::other)?;
    for relative in manifest["copiedPaths"].as_array().into_iter().flatten() {
        let Some(relative) = relative.as_str() else {
            continue;
        };
        let target = worktree_path.join(relative);
        if target.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir)?;
        }
        copy_preserving(&snapshot.join("files").join(relative), &target)?;
    }
    Ok(())
}

/// Checks out a removed worktree again: its branch, or the snapshot's commit when retention
/// reclaimed a temporary branch.
fn restore_removed(
    worktrees_dir: &Path,
    snapshots_dir: &Path,
    workspace_root: &Path,
    worktree_path: &Path,
    branch: Option<&str>,
) -> Result<(), String> {
    let _serialized = PRUNE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if worktree_path.exists() {
        return Ok(());
    }
    // A folder deleted by hand is still registered, and git refuses to check out over it.
    git(workspace_root, &["worktree", "prune"])?;
    let path = worktree_path.to_string_lossy();
    let snapshot = find_snapshot(worktrees_dir, snapshots_dir, worktree_path);
    let has_branch = branch.is_some_and(|branch| {
        git(
            workspace_root,
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
        )
        .is_ok()
    });
    match branch.filter(|_| has_branch) {
        Some(branch) => saint_git::git_create_worktree(workspace_root, &path, branch, false, None),
        None => {
            let head = snapshot
                .as_ref()
                .and_then(|dir| std::fs::read_to_string(dir.join(SNAPSHOT_MANIFEST_FILENAME)).ok())
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|manifest| manifest["head"].as_str().map(str::to_string))
                .ok_or("its branch and its recovery snapshot are gone")?;
            saint_git::git_create_detached_worktree(workspace_root, &path, &head, branch, None)
        }
    }
    .map_err(|e| e.to_string())?;
    if let Some(snapshot) = snapshot {
        // Kept when a file could not be copied back. Otherwise it would shadow a later one.
        match restore_snapshot_files(&snapshot, worktree_path)
            .and_then(|()| std::fs::remove_dir_all(&snapshot))
        {
            Ok(()) => {}
            Err(err) => {
                tracing::warn!(worktree = %path, %err, "managed worktree restore kept its snapshot");
            }
        }
    }
    Ok(())
}

/// Brings back the managed worktree of a chat that is used again. A worktree that is still
/// there, or that Saint does not manage, is left alone.
pub(crate) async fn restore_for_thread(state: &AppState, thread_id: &str) -> Result<(), String> {
    let (workspace_root, worktree_path, branch) = {
        let Some(db) = &state.db else {
            return Ok(());
        };
        let guard = db.lock().map_err(|_| "Database lock poisoned")?;
        let Some(thread) = guard
            .get_thread_json(thread_id)
            .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        let text = |value: &Value| {
            value
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        };
        let Some(worktree_path) = text(&thread["worktreePath"]) else {
            return Ok(());
        };
        let worktree_path = PathBuf::from(worktree_path);
        if worktree_path.exists()
            || !is_managed_worktree_path(&state.config.worktrees_dir, &worktree_path)
        {
            return Ok(());
        }
        let project = thread["projectId"]
            .as_str()
            .and_then(|id| guard.get_project_json(id).ok().flatten());
        let workspace_root = project
            .and_then(|project| text(&project["workspaceRoot"]))
            .ok_or("its project folder is unknown")?;
        let branch = text(&thread["associatedWorktreeBranch"]).or_else(|| text(&thread["branch"]));
        (PathBuf::from(workspace_root), worktree_path, branch)
    };
    let worktrees_dir = state.config.worktrees_dir.clone();
    let snapshots = snapshots_dir(&state.config.base_dir);
    tokio::task::spawn_blocking(move || {
        restore_removed(
            &worktrees_dir,
            &snapshots,
            &workspace_root,
            &worktree_path,
            branch.as_deref(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Runs a retention pass in the background after a thread is archived or deleted.
pub(crate) fn spawn_prune(state: &AppState, event: &'static str) {
    let state = state.clone();
    tokio::spawn(async move {
        if let Err(err) = prune_projected(&state).await {
            tracing::warn!(event, %err, "thread lifecycle cleanup skipped managed worktree prune");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        id: &str,
        archived: Option<&str>,
        deleted: Option<&str>,
        path: &str,
    ) -> ManagedWorktreeThreadRow {
        ManagedWorktreeThreadRow {
            id: id.into(),
            archived_at: archived.map(Into::into),
            deleted_at: deleted.map(Into::into),
            worktree_path: Some(path.into()),
            associated_worktree_path: None,
            last_activity_at: Some("2026-01-01T00:00:00.000Z".into()),
        }
    }

    #[test]
    fn temporary_branches_match_typescript() {
        assert!(is_temporary_worktree_branch("saint/0123abcd"));
        assert!(is_temporary_worktree_branch(" Saint/0123ABCD "));
        assert!(!is_temporary_worktree_branch("saint/feature"));
        assert!(!is_temporary_worktree_branch("other/0123abcd"));
        assert!(!is_temporary_worktree_branch("saint/0123abcd/x"));
        assert!(!is_temporary_worktree_branch("main"));
        assert_eq!(hash_namespace(""), 0xcbf2_9ce4_8422_2325);
    }

    #[test]
    fn classification_keeps_active_unowned_and_the_newest_archived() {
        let entry = |p: &str| ManagedWorktree {
            path: p.into(),
            workspace_root: "/repo".into(),
        };
        let mut inventory = vec![
            entry("/wt/active"),
            entry("/wt/deleted"),
            entry("/wt/unowned"),
        ];
        let mut threads = vec![
            row("active", None, None, "/wt/active"),
            // A deleted thread sharing an active worktree never removes it.
            row("gone-shared", None, Some("2026-01-01"), "/wt/active"),
            row(
                "gone",
                Some("2026-01-01"),
                Some("2026-01-02"),
                "/wt/deleted",
            ),
        ];
        for i in 0..(RETENTION_COUNT + 2) {
            let path = format!("/wt/archived-{i:02}");
            inventory.push(entry(&path));
            threads.push(row(
                &format!("archived-{i:02}"),
                Some(&format!("2026-02-{:02}T00:00:00.000Z", i + 1)),
                None,
                &path,
            ));
        }
        let canonical = threads
            .iter()
            .filter_map(|t| t.worktree_path.clone())
            .map(|p| (p.clone(), p))
            .collect();
        let candidates = classify_removal_candidates(&inventory, &threads, &canonical, None);
        let summary: Vec<(&str, RemovalReason)> = candidates
            .iter()
            .map(|c| (c.entry.path.as_str(), c.reason))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("/wt/deleted", RemovalReason::Deleted),
                ("/wt/archived-01", RemovalReason::ArchivedRetention),
                ("/wt/archived-00", RemovalReason::ArchivedRetention),
            ]
        );
    }

    #[test]
    fn idle_archived_worktrees_go_once_every_owner_is_idle() {
        let inventory: Vec<ManagedWorktree> =
            ["/wt/idle", "/wt/recent", "/wt/shared", "/wt/active"]
                .iter()
                .map(|path| ManagedWorktree {
                    path: (*path).into(),
                    workspace_root: "/repo".into(),
                })
                .collect();
        let archived = Some("2026-02-01T00:00:00.000Z");
        let used_later = |mut thread: ManagedWorktreeThreadRow| {
            thread.last_activity_at = Some("2026-01-20T00:00:00.000Z".into());
            thread
        };
        let threads = vec![
            row("idle", archived, None, "/wt/idle"),
            used_later(row("recent", archived, None, "/wt/recent")),
            row("shared-idle", archived, None, "/wt/shared"),
            used_later(row("shared-recent", archived, None, "/wt/shared")),
            row("active-idle", archived, None, "/wt/active"),
            row("active", None, None, "/wt/active"),
        ];
        let canonical = threads
            .iter()
            .filter_map(|t| t.worktree_path.clone())
            .map(|p| (p.clone(), p))
            .collect();
        let cutoff = chrono::DateTime::parse_from_rfc3339("2026-01-10T00:00:00.000Z")
            .unwrap()
            .timestamp_millis();
        let removed = |cutoff| -> Vec<(String, RemovalReason)> {
            classify_removal_candidates(&inventory, &threads, &canonical, cutoff)
                .into_iter()
                .map(|c| (c.entry.path, c.reason))
                .collect()
        };
        assert_eq!(
            removed(Some(cutoff)),
            vec![("/wt/idle".to_string(), RemovalReason::ArchivedIdle)]
        );
        assert!(removed(None).is_empty());
    }

    #[test]
    fn snapshot_paths_match_typescript() {
        let path = snapshot_output_path(Path::new("/s"), "thread:1/ä", "/wt/a");
        let digest = hex::encode(Sha256::digest(b"/wt/a"));
        assert_eq!(
            path,
            Path::new("/s").join(format!("thread-1-{}", &digest[..12]))
        );
        let path = snapshot_output_path(Path::new("/s"), "::", "/wt/a");
        assert_eq!(
            path,
            Path::new("/s").join(format!("thread-{}", &digest[..12]))
        );
        assert!(is_staging_dir("thread-abc.tmp-x1Y2z3"));
        assert!(!is_staging_dir("thread-abc"));
    }

    fn git_ok(cwd: &Path, args: &[&str]) -> String {
        saint_git::run_git_with_env(cwd, args, None).expect("git")
    }

    #[test]
    fn prune_snapshots_and_removes_old_worktrees_but_keeps_dirty_ones() {
        let tmp = std::env::temp_dir().join(format!("saint-mwt-{}", uuid::Uuid::new_v4()));
        let repo = tmp.join("repo");
        let worktrees = tmp.join("worktrees");
        let snapshots = tmp.join("snapshots");
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init", "-q"]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git_ok(&repo, &["add", "."]);
        git_ok(
            &repo,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "-m",
                "init",
            ],
        );
        let add = |name: &str, branch: &str| {
            let path = worktrees.join(name).join("wt");
            git_ok(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    branch,
                    &path.to_string_lossy(),
                ],
            );
            canonical_path(&path.to_string_lossy())
        };
        let clean = add("clean", "saint/0123abcd");
        let dirty = add("dirty", "saint/89abcdef");
        let kept = add("kept", "feature/kept");
        std::fs::write(Path::new(&dirty).join("new.txt"), "untracked\n").unwrap();
        let threads = vec![
            row("t-clean", None, Some("2026-01-01"), &clean),
            row("t-dirty", None, Some("2026-01-01"), &dirty),
            row("t-kept", None, None, &kept),
        ];

        let left = prune(&worktrees, &snapshots, &threads, None, |_| true).unwrap();
        let left: Vec<&str> = left.iter().map(|e| e.path.as_str()).collect();
        assert!(!left.contains(&clean.as_str()), "{left:?}");
        assert!(left.contains(&dirty.as_str()) && left.contains(&kept.as_str()));
        assert!(!Path::new(&clean).exists());
        // The per-worktree folder went with it; the temporary branch was reclaimed.
        assert!(!worktrees.join("clean").exists());
        assert!(git_ok(&repo, &["branch", "--list", "saint/0123abcd"])
            .trim()
            .is_empty());
        // Both candidates were snapshotted; the dirty one keeps its untracked file there.
        let dirty_snapshot = snapshot_output_path(&snapshots, "t-dirty", &dirty);
        assert!(dirty_snapshot.join("files/new.txt").is_file());
        let manifest: Value = serde_json::from_str(
            &std::fs::read_to_string(dirty_snapshot.join(SNAPSHOT_MANIFEST_FILENAME)).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["sourceWorktree"], dirty.as_str());
        assert_eq!(manifest["copiedPaths"], serde_json::json!(["new.txt"]));
        assert!(snapshot_output_path(&snapshots, "t-clean", &clean)
            .join(SNAPSHOT_MANIFEST_FILENAME)
            .is_file());

        // Snapshots expire after 30 days; fresh ones stay.
        let later = SystemTime::now() + SNAPSHOT_RETENTION + Duration::from_secs(60);
        assert!(prune_expired_snapshots(&snapshots, SystemTime::now()).is_empty());
        assert_eq!(prune_expired_snapshots(&snapshots, later).len(), 2);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn archive_cleanup_checks_the_archive_and_explicit_removal_drops_snapshots() {
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        let repo = tmp.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init", "-q"]);
        git_ok(
            &repo,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        let add = |name: &str, branch: &str| {
            let path = state.config.worktrees_dir.join(name).join("wt");
            git_ok(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    branch,
                    &path.to_string_lossy(),
                ],
            );
            canonical_path(&path.to_string_lossy())
        };
        let wt_a = add("a", "saint/0123abcd");
        let wt_b = add("b", "saint/89abcdef");
        let now = crate::rpc::features::now_iso();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            for (id, path) in [("a", &wt_a), ("b", &wt_b), ("c", &wt_b)] {
                db.upsert_thread(
                    id,
                    "p-1",
                    id,
                    "{}",
                    "full-access",
                    "default",
                    None,
                    Some(path),
                    "worktree",
                    &now,
                    &now,
                )
                .unwrap();
            }
        }
        let archive = |id: &'static str| {
            let state = state.clone();
            async move {
                crate::rpc::orchestration::dispatch_command(
                    state,
                    serde_json::json!({
                        "type": "thread.archive",
                        "commandId": format!("archive-{id}"),
                        "threadId": id,
                    }),
                )
                .await
                .unwrap()["sequence"]
                    .as_i64()
                    .unwrap()
            }
        };
        let seq_a = archive("a").await;
        let seq_b = archive("b").await;
        let remove = |path: String, cleanup: Option<Value>| {
            let state = state.clone();
            let repo = repo.clone();
            async move {
                remove_worktree_for_rpc(&state, &repo, &path, false, false, cleanup.as_ref()).await
            }
        };
        let cleanup =
            |id: &str, seq: i64| Some(serde_json::json!({"threadId": id, "archiveSequence": seq}));

        assert_eq!(
            remove(wt_a.clone(), cleanup("a", seq_b)).await,
            Err(ARCHIVE_CLEANUP_UNSAFE.to_string())
        );
        assert_eq!(
            remove(wt_b.clone(), cleanup("b", seq_b)).await,
            Err("Another task still refers to this worktree.".to_string())
        );
        // Git would delete an ignored file without a word.
        std::fs::write(repo.join(".git/info/exclude"), "local.db\n").unwrap();
        let database = Path::new(&wt_a).join("local.db");
        std::fs::write(&database, "rows").unwrap();
        let kept = remove(wt_a.clone(), cleanup("a", seq_a)).await.unwrap_err();
        assert!(kept.contains("local.db"), "{kept}");
        std::fs::remove_file(&database).unwrap();
        remove(wt_a.clone(), cleanup("a", seq_a)).await.unwrap();
        assert!(!Path::new(&wt_a).exists());
        // Asking again is no failure, but only for a worktree that can have been one of ours.
        remove(wt_a.clone(), None).await.unwrap();
        let elsewhere = repo.join("no-such-worktree").to_string_lossy().into_owned();
        assert!(remove(elsewhere, None).await.is_err());
        assert!(!state.config.worktrees_dir.join("a").exists());
        // Archive cleanup never reclaims the branch.
        assert!(!git_ok(&repo, &["branch", "--list", "saint/0123abcd"])
            .trim()
            .is_empty());

        // An explicit removal discards the worktree's recovery snapshots.
        let snapshots = snapshots_dir(&state.config.base_dir);
        let snapshot = snapshot_output_path(&snapshots, "b", &wt_b);
        std::fs::create_dir_all(&snapshot).unwrap();
        let unrelated = snapshot_output_path(&snapshots, "x", "/elsewhere");
        std::fs::create_dir_all(&unrelated).unwrap();
        remove(wt_b.clone(), None).await.unwrap();
        assert!(!Path::new(&wt_b).exists() && !snapshot.exists());
        assert!(unrelated.exists());
        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn an_idle_worktree_is_removed_and_comes_back_with_its_chat() {
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        let repo = tmp.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init", "-q"]);
        std::fs::write(repo.join(".gitignore"), ".env\nnode_modules/\n*.sqlite\n").unwrap();
        std::fs::write(repo.join(".worktreeinclude"), ".env\n").unwrap();
        git_ok(&repo, &["add", "."]);
        let commit = |cwd: &Path, message: &str| {
            git_ok(
                cwd,
                &[
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "user.name=t",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    message,
                ],
            );
        };
        commit(&repo, "init");
        let now = chrono::Utc::now();
        let old =
            (now - chrono::Duration::days(8)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut paths = HashMap::new();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.connection()
                .execute(
                    "INSERT INTO projection_projects (project_id, title, workspace_root, scripts_json, created_at, updated_at)
                     VALUES ('p-1', 'p', ?1, '[]', ?2, ?2)",
                    [repo.to_string_lossy().as_ref(), old.as_str()],
                )
                .unwrap();
            for (id, branch) in [("idle", "saint/0123abcd"), ("detached", "saint/89abcdef")] {
                let path = state.config.worktrees_dir.join(id).join("wt");
                let recorded = path.to_string_lossy().into_owned();
                git_ok(&repo, &["worktree", "add", "-q", "-b", branch, &recorded]);
                commit(&path, id);
                db.upsert_thread(
                    id,
                    "p-1",
                    id,
                    "{}",
                    "full-access",
                    "default",
                    Some(branch),
                    Some(&recorded),
                    "worktree",
                    &old,
                    &old,
                )
                .unwrap();
                paths.insert(id, path);
            }
        }
        std::fs::write(paths["idle"].join(".env"), "KEY=1\n").unwrap();
        git_ok(&paths["detached"], &["checkout", "-q", "--detach"]);
        std::fs::create_dir(paths["idle"].join("node_modules")).unwrap();
        std::fs::write(paths["idle"].join("node_modules/x.js"), "x").unwrap();
        // Ignored, and in no snapshot: it would be gone for good.
        std::fs::write(paths["idle"].join("local.sqlite"), "rows").unwrap();
        crate::thread_retention::run_sweep(&state, now.timestamp_millis()).await.unwrap();
        assert!(paths["idle"].join("local.sqlite").exists());
        std::fs::remove_file(paths["idle"].join("local.sqlite")).unwrap();
        crate::thread_retention::run_sweep(&state, now.timestamp_millis())
            .await
            .unwrap();
        assert!(!paths["idle"].exists());
        // Commits no branch reaches are never dropped.
        assert!(paths["detached"].exists());

        crate::rpc::orchestration::dispatch_command(
            state.clone(),
            serde_json::json!({
                "type": "thread.unarchive", "commandId": "restore", "threadId": "idle",
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            git_ok(&paths["idle"], &["log", "-1", "--format=%s"]).trim(),
            "idle"
        );
        assert_eq!(
            checked_out_branch(&paths["idle"]).as_deref(),
            Some("saint/0123abcd")
        );
        assert_eq!(
            std::fs::read_to_string(paths["idle"].join(".env")).unwrap(),
            "KEY=1\n"
        );

        // With the branch gone too, the snapshot's commit brings it back.
        let snapshots = snapshots_dir(&state.config.base_dir);
        let canonical = canonical_path(&paths["idle"].to_string_lossy());
        std::fs::create_dir_all(&snapshots).unwrap();
        snapshot_worktree(
            &paths["idle"],
            &snapshot_output_path(&snapshots, "idle", &canonical),
        )
        .unwrap();
        remove_worktree(&repo, &canonical, false, true).unwrap();
        restore_for_thread(&state, "idle").await.unwrap();
        assert_eq!(
            git_ok(&paths["idle"], &["log", "-1", "--format=%s"]).trim(),
            "idle"
        );

        // Nothing left to restore from: say so instead of working in another folder.
        remove_worktree(&repo, &canonical, false, true).unwrap();
        assert!(restore_for_thread(&state, "idle").await.is_err());
        drop(state);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
