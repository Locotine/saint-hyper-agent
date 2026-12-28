//! Git-versioned per-group Library file store (`projectAgent.library.*` RPCs).
//!
//! Direct Rust port of `apps/server/src/projectAgent/libraryStore.ts` and
//! `apps/server/src/projectAgent/libraryGit.ts`:
//! - Confined filesystem operations (symlink escape checks, `.git` and reserved
//!   marker/policy rejection, conflict-safe rename, lstat-safe delete)
//! - Git initialization (`main` branch), automatic commits authored as
//!   `Saint Library <library@saint.local>`, `--follow` history, rename-aware
//!   restore (`git log --follow -M --name-status -z`), and non-interactive
//!   best-effort push status persistence (`.git/saint-push-status.json`).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::rpc_ws::RpcError;

const GIT_DIR_SEGMENT: &str = ".git";
const LIBRARY_MARKER_NAME: &str = ".saint-library";
const LIBRARY_MARKER_HEADING: &str = "saint-library";
const REMOTE_NAME: &str = "saint-library";
const PUSH_TIMEOUT: Duration = Duration::from_secs(20);
const PUSH_BACKOFF_BASE_SECS: i64 = 30;
const PUSH_BACKOFF_MAX_SECS: i64 = 10 * 60;

const IGNORED_ENTRY_NAMES: &[&str] = &[
    ".DS_Store",
    "Thumbs.db",
    ".gitkeep",
    ".gitignore",
    ".gitattributes",
    LIBRARY_MARKER_NAME,
];

const LIBRARY_GITIGNORE: &str = ".DS_Store\nThumbs.db\n";
const LIBRARY_GITATTRIBUTES: &str = "\
*.png binary
*.jpg binary
*.jpeg binary
*.gif binary
*.webp binary
*.bmp binary
*.ico binary
*.pdf binary
*.zip binary
*.tar binary
*.gz binary
*.7z binary
*.mp4 binary
*.mp3 binary
*.wav binary
";

/// Per-project root locks + per-canonical-root git mutation locks so parallel
/// library requests cannot interleave `git add`/`git commit` or root relocation.
#[derive(Default)]
pub struct LibraryLocks {
    root_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    queue_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl LibraryLocks {
    pub async fn project_root_lock(&self, project_id: &str) -> Arc<Mutex<()>> {
        let mut map = self.root_locks.lock().await;
        map.entry(project_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub async fn queue_lock(&self, root: &Path) -> Arc<Mutex<()>> {
        let key = canonicalize_best_effort(root).to_string_lossy().into_owned();
        let mut map = self.queue_locks.lock().await;
        map.entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LibraryPushRecord {
    at: String,
    error: Option<String>,
    fail_count: u32,
}

pub(crate) fn is_git_dir_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(GIT_DIR_SEGMENT)
}

fn is_reserved_entry_name(name: &str) -> bool {
    IGNORED_ENTRY_NAMES
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(name))
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path))
}

pub(crate) fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn default_library_root(state_dir: &Path, project_id: &str) -> PathBuf {
    state_dir
        .join("project-context")
        .join(project_id)
        .join("library")
}

pub fn resolve_library_root(
    state_dir: &Path,
    project_id: &str,
    library_path: Option<&str>,
) -> Result<PathBuf, RpcError> {
    let Some(custom) = library_path.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(default_library_root(state_dir, project_id));
    };
    let p = Path::new(custom);
    if !p.is_absolute()
        || custom
            .split(['/', '\\'])
            .any(|seg| seg == "..")
    {
        return Err(RpcError::with_code(
            "libraryPath must be an absolute path without '..' segments.",
            "INVALID_INPUT",
        ));
    }
    Ok(lexical_normalize(p))
}

/// Validates and normalizes a caller-supplied library-relative path (forward-slash form).
pub fn normalize_library_relative_path(raw: &str) -> Result<String, RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(RpcError::with_code(
            format!("Library path \"{raw}\" is not a valid relative path."),
            "INVALID_INPUT",
        ));
    }
    let slash = trimmed.replace('\\', "/");
    if slash.starts_with('/') {
        return Err(RpcError::with_code(
            format!("Library path \"{raw}\" is not a valid relative path."),
            "INVALID_INPUT",
        ));
    }
    let mut parts = Vec::new();
    for seg in slash.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(RpcError::with_code(
                format!("Library path \"{raw}\" is not a valid relative path."),
                "INVALID_INPUT",
            ));
        }
        if is_git_dir_name(seg) {
            return Err(RpcError::with_code(
                "Library paths cannot address repository metadata.",
                "FORBIDDEN",
            ));
        }
        if is_reserved_entry_name(seg) {
            return Err(RpcError::with_code(
                format!("Library path \"{raw}\" is reserved for Saint."),
                "FORBIDDEN",
            ));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err(RpcError::with_code(
            format!("Library path \"{raw}\" is not a valid relative path."),
            "INVALID_INPUT",
        ));
    }
    Ok(parts.join("/"))
}

pub(crate) fn is_contained_within(root: &Path, candidate: &Path) -> bool {
    candidate == root || candidate.starts_with(root)
}

fn reject_git_metadata(root: &Path, resolved: &Path, display: &str) -> Result<(), RpcError> {
    let real_root = canonicalize_best_effort(root);
    if let Ok(rel) = resolved.strip_prefix(&real_root) {
        if rel
            .components()
            .any(|c| is_git_dir_name(&c.as_os_str().to_string_lossy()))
        {
            return Err(RpcError::with_code(
                format!("Library path \"{display}\" addresses repository metadata."),
                "FORBIDDEN",
            ));
        }
    }
    Ok(())
}

/// Resolves an existing path inside `root` without following symlink escapes.
fn resolve_existing_within_root(root: &Path, relative: &str) -> Result<PathBuf, RpcError> {
    let real_root = std::fs::canonicalize(root)
        .map_err(|_| RpcError::new("Could not resolve the library root."))?;
    let candidate = if relative.is_empty() {
        real_root.clone()
    } else {
        let mut p = real_root.clone();
        for seg in relative.split('/') {
            p.push(seg);
        }
        p
    };
    let resolved = std::fs::canonicalize(&candidate).map_err(|_| {
        RpcError::with_code(
            format!(
                "Library path \"{}\" was not found.",
                if relative.is_empty() { "." } else { relative }
            ),
            "NOT_FOUND",
        )
    })?;
    if !is_contained_within(&real_root, &resolved) {
        return Err(RpcError::with_code(
            format!(
                "Library path \"{}\" escapes the library root.",
                if relative.is_empty() { "." } else { relative }
            ),
            "FORBIDDEN",
        ));
    }
    reject_git_metadata(&real_root, &resolved, if relative.is_empty() { "." } else { relative })?;
    Ok(resolved)
}

/// Resolves a destination path that may not exist yet, verifying every existing ancestor
/// stays contained inside `root` and no existing leaf is a dangling/escaping symlink.
pub(crate) fn resolve_create_target_within_root(
    root: &Path,
    normalized: &str,
) -> Result<PathBuf, RpcError> {
    let real_root = std::fs::canonicalize(root)
        .map_err(|_| RpcError::new("Could not resolve the library root."))?;
    let mut current = real_root.clone();
    let segments: Vec<&str> = normalized.split('/').collect();
    for (idx, seg) in segments.iter().enumerate() {
        current.push(seg);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let target = std::fs::canonicalize(&current).map_err(|_| {
                        RpcError::with_code(
                            format!("Library path \"{normalized}\" escapes the library root."),
                            "FORBIDDEN",
                        )
                    })?;
                    if !is_contained_within(&real_root, &target) {
                        return Err(RpcError::with_code(
                            format!("Library path \"{normalized}\" escapes the library root."),
                            "FORBIDDEN",
                        ));
                    }
                    current = target;
                } else if idx + 1 < segments.len() {
                    let canon = std::fs::canonicalize(&current).map_err(|_| {
                        RpcError::new(format!(
                            "Could not resolve \"{normalized}\" inside the library."
                        ))
                    })?;
                    if !is_contained_within(&real_root, &canon) {
                        return Err(RpcError::with_code(
                            format!("Library path \"{normalized}\" escapes the library root."),
                            "FORBIDDEN",
                        ));
                    }
                    current = canon;
                }
            }
            Err(_) => {
                // Remaining segments do not exist yet; append lexically.
                for rest in &segments[idx + 1..] {
                    current.push(rest);
                }
                break;
            }
        }
    }
    if !is_contained_within(&real_root, &current) {
        return Err(RpcError::with_code(
            format!("Library path \"{normalized}\" escapes the library root."),
            "FORBIDDEN",
        ));
    }
    reject_git_metadata(&real_root, &current, normalized)?;
    Ok(current)
}

#[derive(Debug, Clone)]
struct LibraryMarker {
    owner: Option<String>,
}

fn read_library_marker(root: &Path) -> Option<LibraryMarker> {
    let text = std::fs::read_to_string(root.join(LIBRARY_MARKER_NAME)).ok()?;
    let mut lines = text.lines();
    if lines.next()? != LIBRARY_MARKER_HEADING {
        return None;
    }
    let owner = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    Some(LibraryMarker { owner })
}

fn write_library_marker(root: &Path, project_id: &str) -> Result<(), RpcError> {
    std::fs::write(
        root.join(LIBRARY_MARKER_NAME),
        format!("{LIBRARY_MARKER_HEADING}\n{project_id}\n"),
    )
    .map_err(|e| RpcError::new(format!("Could not write the library marker: {e}")))
}

pub fn assert_library_root_location(
    root: &Path,
    state_dir: &Path,
    groups_workspace_root: &Path,
    studio_workspace_root: &Path,
    is_custom_path: bool,
    project_id: &str,
) -> Result<(), RpcError> {
    let real_root = canonicalize_best_effort(root);
    let real_state = canonicalize_best_effort(state_dir);
    if real_root == real_state || real_state.starts_with(&real_root) {
        return Err(RpcError::with_code(
            format!(
                "Library path \"{}\" cannot be the state directory or one of its ancestors.",
                root.display()
            ),
            "FORBIDDEN",
        ));
    }
    if is_custom_path {
        for ws in [groups_workspace_root, studio_workspace_root] {
            let real_ws = canonicalize_best_effort(ws);
            if real_root == real_ws || real_root.parent() == Some(real_ws.as_path()) {
                return Err(RpcError::with_code(
                    format!(
                        "Library path \"{}\" cannot be a workspace folder.",
                        root.display()
                    ),
                    "FORBIDDEN",
                ));
            }
        }
        let real_context_home = canonicalize_best_effort(&state_dir.join("project-context"));
        if let Ok(rel) = real_root.strip_prefix(&real_context_home) {
            let first = rel
                .components()
                .next()
                .map(|c| c.as_os_str().to_string_lossy().into_owned());
            if first.is_none() || first.as_deref() != Some(project_id) {
                return Err(RpcError::with_code(
                    format!(
                        "Library path \"{}\" is inside another hub's managed area.",
                        root.display()
                    ),
                    "FORBIDDEN",
                ));
            }
        }
    }
    let Ok(meta) = std::fs::metadata(&real_root) else {
        return Ok(());
    };
    if !meta.is_dir() {
        return Err(RpcError::with_code(
            format!("Library path \"{}\" is not a directory.", root.display()),
            "INVALID_INPUT",
        ));
    }
    if let Some(marker) = read_library_marker(&real_root) {
        if marker.owner.as_deref().is_some_and(|o| o != project_id) {
            return Err(RpcError::with_code(
                format!(
                    "Library path \"{}\" already belongs to another hub.",
                    root.display()
                ),
                "FORBIDDEN",
            ));
        }
        return Ok(());
    }
    if real_root.join(GIT_DIR_SEGMENT).exists() {
        if !is_custom_path {
            return Ok(());
        }
        return Err(RpcError::with_code(
            format!(
                "Library path \"{}\" is a git repository that was not created by Saint.",
                root.display()
            ),
            "FORBIDDEN",
        ));
    }
    let mut entries = std::fs::read_dir(&real_root)
        .map_err(|e| RpcError::new(format!("Failed to inspect the library path: {e}")))?;
    if entries.next().is_some() {
        return Err(RpcError::with_code(
            format!(
                "Library path \"{}\" is not empty; pick an empty folder or a Saint-managed location.",
                root.display()
            ),
            "FORBIDDEN",
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Git helpers (Saint Library author identity, literal pathspecs, non-interactive)
// ---------------------------------------------------------------------------

async fn run_library_git(
    root: &Path,
    args: &[&str],
    allow_non_zero: bool,
    extra_push_env: bool,
) -> Result<(i32, String, String), RpcError> {
    let mut cmd = Command::new("git");
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    cmd.current_dir(root)
        .args(["-c", "core.autocrlf=false", "-c", "core.longpaths=true"])
        // A signature check in front of a commit would be read as part of it.
        .args(["-c", "log.showSignature=false"])
        .args(args)
        .env("GIT_AUTHOR_NAME", "Saint Library")
        .env("GIT_AUTHOR_EMAIL", "library@saint.local")
        .env("GIT_COMMITTER_NAME", "Saint Library")
        .env("GIT_COMMITTER_EMAIL", "library@saint.local")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if extra_push_env {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o ConnectTimeout=10");
    }
    let fut = cmd.output();
    let output = if extra_push_env {
        tokio::time::timeout(PUSH_TIMEOUT, fut)
            .await
            .map_err(|_| RpcError::new("Library git push timed out."))?
            .map_err(|e| RpcError::new(format!("Failed to run git: {e}")))?
    } else {
        fut.await
            .map_err(|e| RpcError::new(format!("Failed to run git: {e}")))?
    };
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !allow_non_zero && code != 0 {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else if !stdout.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            format!("git exited with status {code}")
        };
        return Err(RpcError::new(detail));
    }
    Ok((code, stdout, stderr))
}

async fn run_library_git_bytes(
    root: &Path,
    args: &[&str],
    allow_non_zero: bool,
) -> Result<(i32, Vec<u8>, String), RpcError> {
    let mut cmd = Command::new("git");
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let output = cmd
        .current_dir(root)
        .args(["-c", "core.autocrlf=false", "-c", "core.longpaths=true"])
        // A signature check in front of a commit would be read as part of it.
        .args(["-c", "log.showSignature=false"])
        .args(args)
        .env("GIT_AUTHOR_NAME", "Saint Library")
        .env("GIT_AUTHOR_EMAIL", "library@saint.local")
        .env("GIT_COMMITTER_NAME", "Saint Library")
        .env("GIT_COMMITTER_EMAIL", "library@saint.local")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| RpcError::new(format!("Failed to run git: {e}")))?;
    let code = output.status.code().unwrap_or(-1);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !allow_non_zero && code != 0 {
        return Err(RpcError::new(if stderr.trim().is_empty() {
            format!("git exited with status {code}")
        } else {
            stderr.trim().to_string()
        }));
    }
    Ok((code, output.stdout, stderr))
}

pub async fn commit_library_change(root: &Path, message: &str) -> Result<String, RpcError> {
    run_library_git(root, &["add", "-A"], false, false).await?;
    let (_, staged, _) =
        run_library_git(root, &["diff", "--cached", "--name-only"], false, false).await?;
    if staged.trim().is_empty() {
        let (_, head, _) = run_library_git(root, &["rev-parse", "HEAD"], false, false).await?;
        return Ok(head.trim().to_string());
    }
    run_library_git(root, &["commit", "-m", message], false, false).await?;
    let (_, head, _) = run_library_git(root, &["rev-parse", "HEAD"], false, false).await?;
    Ok(head.trim().to_string())
}

pub async fn ensure_library_repo(
    root: &Path,
    project_id: &str,
    is_managed: bool,
) -> Result<(), RpcError> {
    std::fs::create_dir_all(root)
        .map_err(|e| RpcError::new(format!("Failed to create the library root: {e}")))?;
    if root.join(GIT_DIR_SEGMENT).exists() {
        match read_library_marker(root) {
            None => {
                if !is_managed {
                    return Err(RpcError::with_code(
                        format!(
                            "Library root \"{}\" is a git repository that was not created by Saint.",
                            root.display()
                        ),
                        "FORBIDDEN",
                    ));
                }
                write_library_marker(root, project_id)?;
                return Ok(());
            }
            Some(marker) => {
                if marker.owner.as_deref().is_some_and(|o| o != project_id) {
                    return Err(RpcError::with_code(
                        format!(
                            "Library root \"{}\" already belongs to another hub.",
                            root.display()
                        ),
                        "FORBIDDEN",
                    ));
                }
                if marker.owner.is_none() {
                    write_library_marker(root, project_id)?;
                }
                return Ok(());
            }
        }
    }
    run_library_git(root, &["init"], false, false).await?;
    run_library_git(
        root,
        &["symbolic-ref", "HEAD", "refs/heads/main"],
        false,
        false,
    )
    .await?;
    std::fs::write(root.join(".gitignore"), LIBRARY_GITIGNORE)
        .map_err(|e| RpcError::new(format!("Failed to seed .gitignore: {e}")))?;
    std::fs::write(root.join(".gitattributes"), LIBRARY_GITATTRIBUTES)
        .map_err(|e| RpcError::new(format!("Failed to seed .gitattributes: {e}")))?;
    let artifacts_dir = root.join("Artifacts");
    std::fs::create_dir_all(&artifacts_dir)
        .map_err(|e| RpcError::new(format!("Failed to create Artifacts dir: {e}")))?;
    std::fs::write(artifacts_dir.join(".gitkeep"), "")
        .map_err(|e| RpcError::new(format!("Failed to create .gitkeep: {e}")))?;
    write_library_marker(root, project_id)?;
    commit_library_change(root, "Initialize library").await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Public library operations
// ---------------------------------------------------------------------------

pub fn list_library_entries(
    root: &Path,
    relative_path: Option<&str>,
) -> Result<Vec<Value>, RpcError> {
    let normalized_parent = match relative_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => normalize_library_relative_path(raw)?,
        None => String::new(),
    };
    let dir = resolve_existing_within_root(root, &normalized_parent)?;
    let meta = std::fs::metadata(&dir).map_err(|_| {
        RpcError::with_code(
            format!(
                "Library path \"{}\" was not found.",
                if normalized_parent.is_empty() { "." } else { &normalized_parent }
            ),
            "NOT_FOUND",
        )
    })?;
    if !meta.is_dir() {
        return Err(RpcError::with_code(
            format!("Library path \"{normalized_parent}\" is not a directory."),
            "INVALID_INPUT",
        ));
    }

    let read_dir = std::fs::read_dir(&dir)
        .map_err(|e| RpcError::new(format!("Failed to list the library directory: {e}")))?;
    let mut entries: Vec<(bool, String, Value)> = Vec::new();
    for entry_res in read_dir {
        let entry = entry_res
            .map_err(|e| RpcError::new(format!("Failed to inspect library entry: {e}")))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_reserved_entry_name(&name) || is_git_dir_name(&name) {
            continue;
        }
        let Ok(lstat) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if lstat.file_type().is_symlink() {
            continue;
        }
        let is_dir = lstat.is_dir();
        if !is_dir && !lstat.is_file() {
            continue;
        }
        let kind = if is_dir { "directory" } else { "file" };
        let rel = if normalized_parent.is_empty() {
            name.clone()
        } else {
            format!("{normalized_parent}/{name}")
        };
        let modified_at: DateTime<Utc> = lstat
            .modified()
            .unwrap_or(SystemTime::UNIX_EPOCH)
            .into();
        let size_bytes = if is_dir { 0 } else { lstat.len() };
        entries.push((
            is_dir,
            name.clone(),
            json!({
                "name": name,
                "relativePath": rel,
                "kind": kind,
                "sizeBytes": size_bytes,
                "modifiedAt": modified_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            }),
        ));
    }
    entries.sort_by(|a, b| match (a.0, b.0) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a.1.to_lowercase().cmp(&b.1.to_lowercase()).then_with(|| a.1.cmp(&b.1)),
    });
    Ok(entries.into_iter().map(|(_, _, v)| v).collect())
}

pub async fn create_library_directory(
    root: &Path,
    relative_path: &str,
) -> Result<String, RpcError> {
    let normalized = normalize_library_relative_path(relative_path)?;
    let target = resolve_create_target_within_root(root, &normalized)?;
    std::fs::create_dir_all(&target).map_err(|e| {
        RpcError::new(format!(
            "Could not create library directory \"{relative_path}\": {e}"
        ))
    })?;
    let is_empty = std::fs::read_dir(&target)
        .map(|mut rd| rd.next().is_none())
        .unwrap_or(true);
    if is_empty {
        std::fs::write(target.join(".gitkeep"), "")
            .map_err(|e| RpcError::new(format!("Could not create .gitkeep: {e}")))?;
    }
    commit_library_change(root, &format!("Create {normalized}")).await
}

pub async fn rename_library_entry(
    root: &Path,
    from: &str,
    to: &str,
) -> Result<String, RpcError> {
    let norm_from = normalize_library_relative_path(from)?;
    let norm_to = normalize_library_relative_path(to)?;
    let source = resolve_existing_within_root(root, &norm_from)?;
    let destination = resolve_create_target_within_root(root, &norm_to)?;
    if destination.exists() {
        return Err(RpcError::with_code(
            format!("A library entry already exists at \"{to}\"."),
            "CONFLICT",
        ));
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| RpcError::new(format!("Could not create parent directory: {e}")))?;
    }
    std::fs::rename(&source, &destination)
        .map_err(|e| RpcError::new(format!("Could not rename \"{from}\" to \"{to}\": {e}")))?;
    commit_library_change(root, &format!("Rename {norm_from} to {norm_to}")).await
}

pub async fn delete_library_entry(root: &Path, relative_path: &str) -> Result<String, RpcError> {
    let normalized = normalize_library_relative_path(relative_path)?;
    let (parent_rel, leaf) = match normalized.rsplit_once('/') {
        Some((p, l)) => (p, l),
        None => ("", normalized.as_str()),
    };
    let parent_dir = resolve_existing_within_root(root, parent_rel)?;
    let target = parent_dir.join(leaf);
    let lstat = std::fs::symlink_metadata(&target).map_err(|_| {
        RpcError::with_code(
            format!("Library path \"{normalized}\" was not found."),
            "NOT_FOUND",
        )
    })?;
    if lstat.is_dir() && !lstat.file_type().is_symlink() {
        std::fs::remove_dir_all(&target).map_err(|e| {
            RpcError::new(format!("Could not delete library entry \"{normalized}\": {e}"))
        })?;
    } else {
        std::fs::remove_file(&target).map_err(|e| {
            RpcError::new(format!("Could not delete library entry \"{normalized}\": {e}"))
        })?;
    }
    commit_library_change(root, &format!("Delete {normalized}")).await
}

pub async fn library_history(
    root: &Path,
    relative_path: Option<&str>,
) -> Result<Vec<Value>, RpcError> {
    let normalized = match relative_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(normalize_library_relative_path(raw)?),
        None => None,
    };
    let fmt = "--format=%H\x1f%an\x1f%aI\x1f%s";
    let mut args: Vec<&str> = vec!["log", fmt];
    if let Some(ref rel) = normalized {
        args.push("--follow");
        args.push("--");
        args.push(rel.as_str());
    }
    let (_, stdout, _) = run_library_git(root, &args, false, false).await?;
    let mut commits = Vec::new();
    for line in stdout.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut parts = line.split('\x1f');
        let Some(sha) = parts.next().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(author) = parts.next().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(at_raw) = parts.next().filter(|s| !s.is_empty()) else {
            continue;
        };
        let at = DateTime::parse_from_rfc3339(at_raw)
            .map(|dt| dt.with_timezone(&Utc).to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            .unwrap_or_else(|_| at_raw.to_string());
        let msg_rest: Vec<&str> = parts.collect();
        let message = msg_rest.join("\x1f");
        let message = if message.trim().is_empty() {
            "(no message)".to_string()
        } else {
            message
        };
        commits.push(json!({
            "sha": sha,
            "author": author,
            "at": at,
            "message": message,
        }));
    }
    Ok(commits)
}

fn is_valid_full_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

async fn library_path_exists_at_commit(root: &Path, name: &str, sha: &str) -> Result<bool, RpcError> {
    let (code, stdout, _) = run_library_git_bytes(
        root,
        &["ls-tree", "-z", "--name-only", sha, "--", name],
        true,
    )
    .await?;
    if code != 0 {
        return Ok(false);
    }
    Ok(stdout
        .split(|&b| b == 0)
        .any(|entry| std::str::from_utf8(entry).ok() == Some(name)))
}

async fn resolve_library_path_at_commit(
    root: &Path,
    relative_path: &str,
    sha: &str,
) -> Result<Option<String>, RpcError> {
    if library_path_exists_at_commit(root, relative_path, sha).await? {
        return Ok(Some(relative_path.to_string()));
    }
    let (_, stdout, _) = run_library_git_bytes(
        root,
        &[
            "log",
            "--format=%H",
            "--follow",
            "-M",
            "--name-status",
            "-z",
            "--",
            relative_path,
        ],
        false,
    )
    .await?;
    let tokens: Vec<String> = stdout
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect();
    let mut current = relative_path.to_string();
    let mut idx = 0usize;
    while idx < tokens.len() {
        let token = &tokens[idx];
        let trimmed_nl = token.strip_prefix('\n').unwrap_or(token);
        if is_valid_full_sha(trimmed_nl) {
            let (code, _, _) = run_library_git(
                root,
                &["merge-base", "--is-ancestor", trimmed_nl, sha],
                true,
                false,
            )
            .await?;
            if code == 0 {
                let exists = library_path_exists_at_commit(root, &current, sha).await?;
                return Ok(exists.then_some(current));
            }
        } else if trimmed_nl.starts_with('R')
            && trimmed_nl[1..].bytes().all(|b| b.is_ascii_digit())
        {
            if let (Some(from), Some(to)) = (tokens.get(idx + 1), tokens.get(idx + 2)) {
                if to == &current {
                    current = from.clone();
                }
            }
            idx += 2;
        }
        idx += 1;
    }
    Ok(None)
}

pub async fn restore_library_entry(
    root: &Path,
    relative_path: &str,
    sha: &str,
) -> Result<String, RpcError> {
    let normalized = normalize_library_relative_path(relative_path)?;
    if !is_valid_full_sha(sha) {
        return Err(RpcError::with_code(
            format!("Commit \"{sha}\" is not a valid 40-character library commit sha."),
            "INVALID_INPUT",
        ));
    }
    let commit_spec = format!("{sha}^{{commit}}");
    run_library_git(
        root,
        &["rev-parse", "--verify", "--quiet", &commit_spec],
        false,
        false,
    )
    .await
    .map_err(|_| {
        RpcError::with_code(
            format!("Commit \"{sha}\" was not found in the library."),
            "NOT_FOUND",
        )
    })?;

    let path_at_sha = resolve_library_path_at_commit(root, &normalized, sha)
        .await?
        .ok_or_else(|| {
            RpcError::with_code(
                format!(
                    "Library path \"{normalized}\" did not exist at commit {}.",
                    &sha[..7]
                ),
                "NOT_FOUND",
            )
        })?;

    run_library_git(root, &["checkout", sha, "--", &path_at_sha], false, false).await?;
    if path_at_sha != normalized {
        run_library_git(root, &["mv", "-f", "--", &path_at_sha, &normalized], false, false).await?;
    }
    commit_library_change(root, &format!("Restore {normalized} from {}", &sha[..7])).await
}

// ---------------------------------------------------------------------------
// Remote push & durable push status
// ---------------------------------------------------------------------------

fn push_status_path(root: &Path) -> PathBuf {
    root.join(GIT_DIR_SEGMENT).join("saint-push-status.json")
}

pub fn read_library_push_status(root: &Path) -> (Option<String>, Option<String>) {
    let Ok(raw) = std::fs::read_to_string(push_status_path(root)) else {
        return (None, None);
    };
    let Ok(rec) = serde_json::from_str::<LibraryPushRecord>(&raw) else {
        return (None, None);
    };
    (Some(rec.at), rec.error)
}

fn write_push_record(root: &Path, rec: &LibraryPushRecord) {
    if let Ok(raw) = serde_json::to_string(rec) {
        let _ = std::fs::write(push_status_path(root), raw);
    }
}

pub fn is_valid_library_remote_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    if trimmed.starts_with("https://") || trimmed.starts_with("ssh://") {
        return trimmed.len() > 8;
    }
    if let Some(rest) = trimmed.strip_prefix("git@") {
        if let Some((host, path)) = rest.split_once(':') {
            return !host.is_empty()
                && !path.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
        }
    }
    false
}

pub fn redact_remote_urls_in_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest
        .find("https://")
        .into_iter()
        .chain(rest.find("http://"))
        .chain(rest.find("ssh://"))
        .min()
    {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let scheme_end = after.find("://").unwrap() + 3;
        out.push_str(&after[..scheme_end]);
        let body = &after[scheme_end..];
        let tok_end = body
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(body.len());
        let authority = &body[..tok_end];
        if let Some(at) = authority.rfind('@') {
            out.push_str(&authority[at + 1..]);
        } else {
            out.push_str(authority);
        }
        rest = &body[tok_end..];
    }
    out.push_str(rest);
    out
}

pub async fn push_library_if_configured(
    root: &Path,
    library_remote_url: Option<&str>,
    push_on_change: bool,
) {
    let Some(remote_url) = library_remote_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    if !push_on_change {
        return;
    }
    if !is_valid_library_remote_url(remote_url) {
        write_push_record(
            root,
            &LibraryPushRecord {
                at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                error: Some(
                    "The library remote URL must start with https:// or ssh:// or use git@host:path form."
                        .to_string(),
                ),
                fail_count: 1,
            },
        );
        return;
    }
    if let Ok(raw) = std::fs::read_to_string(push_status_path(root)) {
        if let Ok(prev) = serde_json::from_str::<LibraryPushRecord>(&raw) {
            if prev.error.is_some() && prev.fail_count > 0 {
                if let Ok(ts) = DateTime::parse_from_rfc3339(&prev.at) {
                    let backoff = (PUSH_BACKOFF_BASE_SECS * i64::from(prev.fail_count))
                        .min(PUSH_BACKOFF_MAX_SECS);
                    if (Utc::now() - ts.with_timezone(&Utc)).num_seconds() < backoff {
                        return;
                    }
                }
            }
        }
    }

    let push_res: Result<(), RpcError> = async {
        let (_, remotes, _) = run_library_git(root, &["remote"], false, true).await?;
        if remotes.lines().any(|line| line.trim() == REMOTE_NAME) {
            run_library_git(root, &["remote", "set-url", REMOTE_NAME, remote_url], false, true)
                .await?;
        } else {
            run_library_git(root, &["remote", "add", REMOTE_NAME, remote_url], false, true).await?;
        }
        run_library_git(
            root,
            &["push", "--set-upstream", REMOTE_NAME, "main"],
            false,
            true,
        )
        .await?;
        Ok(())
    }
    .await;

    let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    match push_res {
        Ok(()) => write_push_record(
            root,
            &LibraryPushRecord {
                at: now,
                error: None,
                fail_count: 0,
            },
        ),
        Err(err) => {
            let prev_fails = std::fs::read_to_string(push_status_path(root))
                .ok()
                .and_then(|raw| serde_json::from_str::<LibraryPushRecord>(&raw).ok())
                .filter(|r| r.error.is_some())
                .map(|r| r.fail_count)
                .unwrap_or(0);
            write_push_record(
                root,
                &LibraryPushRecord {
                    at: now,
                    error: Some(redact_remote_urls_in_text(&err.message)),
                    fail_count: prev_fails.saturating_add(1),
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "saint-lib-test-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn normalizes_and_rejects_reserved_or_escaping_paths() {
        assert_eq!(
            normalize_library_relative_path("docs/brief.md").unwrap(),
            "docs/brief.md"
        );
        assert_eq!(
            normalize_library_relative_path("docs\\nested\\a.txt").unwrap(),
            "docs/nested/a.txt"
        );
        assert!(normalize_library_relative_path("../escape.txt").is_err());
        assert!(normalize_library_relative_path("/etc/passwd").is_err());
        assert!(normalize_library_relative_path(".git/config").is_err());
        assert!(normalize_library_relative_path(".GIT/HEAD").is_err());
        assert!(normalize_library_relative_path(".gitignore").is_err());
        assert!(normalize_library_relative_path(".saint-library").is_err());
    }

    #[test]
    fn redacts_userinfo_in_remote_urls() {
        assert_eq!(
            redact_remote_urls_in_text("fatal: https://user:secret@github.com/org/repo.git failed"),
            "fatal: https://github.com/org/repo.git failed"
        );
    }

    #[tokio::test]
    async fn full_library_lifecycle_mkdir_rename_history_restore_and_delete() {
        let state_dir = temp_dir("lifecycle");
        let root = default_library_root(&state_dir, "proj-1");
        ensure_library_repo(&root, "proj-1", true).await.expect("init");

        // Initial listing contains seeded Artifacts/ folder.
        let initial = list_library_entries(&root, None).expect("list initial");
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0]["name"], "Artifacts");
        assert_eq!(initial[0]["kind"], "directory");

        // Create directory & file
        let sha_mkdir = create_library_directory(&root, "Notes").await.expect("mkdir");
        assert_eq!(sha_mkdir.len(), 40);
        std::fs::write(root.join("Notes/spec.md"), "v1\n").expect("write v1");
        let sha_v1 = commit_library_change(&root, "Add spec v1").await.expect("commit v1");

        std::fs::write(root.join("Notes/spec.md"), "v2\n").expect("write v2");
        let sha_v2 = commit_library_change(&root, "Update spec v2").await.expect("commit v2");
        assert_ne!(sha_v1, sha_v2);

        // Rename across filenames and verify rename-aware restore
        let _sha_rename = rename_library_entry(&root, "Notes/spec.md", "Notes/spec-renamed.md")
            .await
            .expect("rename");
        // A user who shows signatures in `git log`, and a signed commit (valid or not).
        run_library_git(&root, &["config", "log.showSignature", "true"], false, false)
            .await
            .expect("config");
        let (_, commit, _) = run_library_git(&root, &["cat-file", "commit", "HEAD"], false, false)
            .await
            .expect("commit");
        let signature = "\ngpgsig -----BEGIN SSH SIGNATURE-----\n AAAA\n -----END SSH SIGNATURE-----\n\n";
        let signed = root.join(".git/signed");
        std::fs::write(&signed, commit.replacen("\n\n", signature, 1)).expect("signed");
        let write = ["hash-object", "-t", "commit", "-w", ".git/signed"];
        let (_, id, _) = run_library_git(&root, &write, false, false).await.expect("object");
        run_library_git(&root, &["update-ref", "HEAD", id.trim()], false, false)
            .await
            .expect("head");

        let hist = library_history(&root, Some("Notes/spec-renamed.md"))
            .await
            .expect("history");
        assert!(hist.len() >= 2);

        let _sha_restore = restore_library_entry(&root, "Notes/spec-renamed.md", &sha_v1)
            .await
            .expect("restore pre-rename sha");
        let restored = std::fs::read_to_string(root.join("Notes/spec-renamed.md")).expect("read");
        assert_eq!(restored, "v1\n");

        // Delete entry
        let _sha_del = delete_library_entry(&root, "Notes/spec-renamed.md")
            .await
            .expect("delete");
        assert!(!root.join("Notes/spec-renamed.md").exists());

        let _ = std::fs::remove_dir_all(&state_dir);
    }
}
