//! Native RPC handlers for `projects.*`, `filesystem.browse`, `shell.openInEditor`,
//! `git.*`, `gitLabAuth.*`, `githubInbox.*`, and `pullRequests.*`.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use walkdir::WalkDir;

use crate::{
    http_native::resolve_contained_path,
    rpc_ws::{encode_chunk, encode_exit_err, encode_exit_ok, RpcError, RpcOutcome},
    AppState,
};

pub(crate) fn no_window_cmd(program: impl AsRef<std::ffi::OsStr>) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    // Child commands must not consume the desktop parent lifetime pipe.
    cmd.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    cmd
}

impl crate::DevServerProcess {
    pub(crate) async fn stop(&mut self) -> Result<(), RpcError> {
        let failed = |e: std::io::Error| RpcError::new(format!("Failed to stop dev server: {e}"));
        if self.child.try_wait().map_err(failed)?.is_some() {
            return Ok(());
        }
        #[cfg(windows)]
        {
            // The managed process is cmd.exe. Killing only it leaves the actual server running.
            let pid = self
                .child
                .id()
                .ok_or_else(|| RpcError::new("Missing dev server PID."))?;
            let system = std::env::var_os("SystemRoot")
                .ok_or_else(|| RpcError::new("Missing SystemRoot."))?;
            let status = no_window_cmd(std::path::Path::new(&system).join("System32/taskkill.exe"))
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await
                .map_err(failed)?;
            if !status.success() && self.child.try_wait().map_err(failed)?.is_none() {
                return Err(RpcError::new(format!(
                    "Failed to stop dev server tree: {status}"
                )));
            }
            self.child.wait().await.map_err(failed)?;
        }
        #[cfg(not(windows))]
        self.child.kill().await.map_err(failed)?;
        Ok(())
    }
}

fn pull_requests_unavailable_error(reason: &str, message: impl Into<String>) -> RpcError {
    RpcError::with_tag("PullRequestsUnavailableError", message)
        .with_extra_field("reason", json!(reason))
}

fn classify_gh_failure(stderr: &str) -> RpcError {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("not logged into")
        || lower.contains("gh auth login")
        || lower.contains("authentication required")
        || lower.contains("bad credentials")
        || lower.contains("401")
    {
        pull_requests_unavailable_error(
            "gh-not-authenticated",
            "GitHub CLI (`gh`) is not authenticated. Run `gh auth login`.",
        )
    } else if lower.contains("rate limit") || lower.contains("403") {
        pull_requests_unavailable_error(
            "rate-limited",
            "GitHub API rate limit reached. Try again later.",
        )
    } else {
        RpcError::new(if stderr.trim().is_empty() {
            "GitHub CLI command failed."
        } else {
            stderr.trim()
        })
    }
}

fn file_version_sha256(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

fn req_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::new(format!("Missing required field: {key}")))
}

fn checkout_branch(cwd: &Path, branch: &str) -> Result<(), RpcError> {
    saint_git::git_checkout(cwd, branch).map_err(|err| {
        let reason = match err {
            saint_git::GitError::CommandFailed { stderr, .. } => stderr,
            other => other.to_string(),
        };
        RpcError::exception("Error", format!(
            "Git command failed in GitCore.checkoutBranch.checkout: git checkout {branch} ({}) - {}",
            cwd.display(), reason.trim()
        ))
    })
}

fn is_ignored_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | "node_modules" | "target" | "dist" | ".next" | ".turbo" | ".cache"
    )
}

const LOCAL_SEARCH_MAX_DEPTH: usize = 6;
const LOCAL_SEARCH_DEFAULT_LIMIT: usize = 50;
const LOCAL_SEARCH_TIME_BUDGET: Duration = Duration::from_millis(600);

/// Caches, VCS metadata and user-private areas skipped by the composer's local search.
fn is_local_search_ignored_name(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | ".hg"
            | ".svn"
            | ".DS_Store"
            | ".Trash"
            | "node_modules"
            | ".next"
            | ".turbo"
            | ".cache"
            | ".convex"
            | ".pnpm-store"
            | ".yarn"
            | ".gradle"
            | ".m2"
            | ".nuget"
            | ".bundle"
            | "Library"
            | "Pods"
            | "dist"
            | "build"
            | "out"
            | "target"
            | "vendor"
            | "__pycache__"
            | ".venv"
            | "venv"
    )
}

/// Strips mention/path noise (`@`, `/`, `./`) but keeps a leading `.`, which opts the
/// search into dotfiles.
fn normalize_local_search_query(input: &str) -> String {
    let mut query = input.trim();
    loop {
        if let Some(rest) = query.strip_prefix("./") {
            query = rest;
        } else if let Some(rest) = query.strip_prefix('@').or_else(|| query.strip_prefix('/')) {
            query = rest;
        } else {
            break;
        }
    }
    query.to_lowercase()
}

/// Fuzzy score for `query` as an ordered subsequence of `value` (lower is better).
fn score_subsequence_match(value: &[char], query: &[char]) -> Option<usize> {
    if query.is_empty() {
        return Some(0);
    }
    let mut query_index = 0;
    let mut first_match: Option<usize> = None;
    let mut previous_match: Option<usize> = None;
    let mut gap_penalty = 0;
    for (value_index, ch) in value.iter().enumerate() {
        if *ch != query[query_index] {
            continue;
        }
        first_match.get_or_insert(value_index);
        if let Some(prev) = previous_match {
            gap_penalty += value_index - prev - 1;
        }
        previous_match = Some(value_index);
        query_index += 1;
        if query_index == query.len() {
            let first = first_match.unwrap_or(value_index);
            let span_penalty = value_index - first + 1 - query.len();
            let length_penalty = value.len().saturating_sub(query.len()).min(64);
            return Some(first * 2 + gap_penalty * 3 + span_penalty + length_penalty);
        }
    }
    None
}

/// Exact name 0, prefix 2, substring 5, fuzzy subsequence 100+.
fn score_local_name(name: &str, query: &str) -> Option<usize> {
    let name = name.to_lowercase();
    if name == query {
        return Some(0);
    }
    if name.starts_with(query) {
        return Some(2);
    }
    if name.contains(query) {
        return Some(5);
    }
    let name_chars: Vec<char> = name.chars().collect();
    let query_chars: Vec<char> = query.chars().collect();
    score_subsequence_match(&name_chars, &query_chars).map(|score| 100 + score)
}

/// Orders by score, then path (case-insensitive first), and keeps the best `limit`.
fn rank_and_truncate(ranked: &mut Vec<(usize, String, Value)>, limit: usize) {
    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
            .then_with(|| a.1.cmp(&b.1))
    });
    ranked.truncate(limit);
}

/// Breadth-first name search under `root` for the composer's local file picker. Entries
/// carry absolute `path` and `parentPath`. `truncated` is set when the time budget ends
/// the walk early.
fn search_local_entries(
    root: &Path,
    query: &str,
    limit: usize,
    include_files: bool,
) -> (Vec<Value>, bool) {
    let include_dotfiles = query.starts_with('.');
    let deadline = std::time::Instant::now() + LOCAL_SEARCH_TIME_BUDGET;
    let mut ranked: Vec<(usize, String, Value)> = Vec::new();
    let mut truncated = false;
    let mut current_level: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    'walk: while !current_level.is_empty() {
        let mut next_level = Vec::new();
        for (dir, depth) in current_level {
            if std::time::Instant::now() > deadline {
                truncated = true;
                break 'walk;
            }
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            let parent_path = dir.to_string_lossy().into_owned();
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.is_empty()
                    || is_local_search_ignored_name(&name)
                    || (!include_dotfiles && name.starts_with('.'))
                {
                    continue;
                }
                // Like `Dirent.isDirectory()`/`isFile()`: symlinks are not followed.
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                let is_dir = file_type.is_dir();
                if !is_dir && !file_type.is_file() {
                    continue;
                }
                if !is_dir && !include_files {
                    continue;
                }
                let child = entry.path();
                if let Some(score) = score_local_name(&name, query) {
                    let path = child.to_string_lossy().into_owned();
                    ranked.push((
                        score,
                        path.clone(),
                        json!({
                            "path": path,
                            "name": name,
                            "kind": if is_dir { "directory" } else { "file" },
                            "parentPath": parent_path,
                        }),
                    ));
                }
                if is_dir && depth + 1 < LOCAL_SEARCH_MAX_DEPTH {
                    next_level.push((child, depth + 1));
                }
            }
        }
        // Keep memory bounded on huge trees: only the best `limit` can ever be returned.
        if ranked.len() > limit.saturating_mul(8) {
            rank_and_truncate(&mut ranked, limit);
        }
        current_level = next_level;
    }
    rank_and_truncate(&mut ranked, limit);
    (ranked.into_iter().map(|(_, _, v)| v).collect(), truncated)
}

/// Drops `.` and folds `..` without touching the filesystem (like Node's `path.resolve`).
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `.`, `..`, `./…` or `../…` (either separator): relative to the current project.
fn is_explicit_relative_path(value: &str) -> bool {
    value == "."
        || value == ".."
        || ["./", "../", ".\\", "..\\"]
            .iter()
            .any(|prefix| value.starts_with(prefix))
}

/// Absolute path for a `filesystem.browse` input: `~` expands to `home`, explicit relative
/// paths resolve against the request's project `cwd` (required), other relative paths
/// against the server working directory.
fn resolve_browse_target(
    partial: &str,
    cwd: Option<&str>,
    home: &Path,
    server_cwd: &Path,
) -> Result<PathBuf, RpcError> {
    #[cfg(not(windows))]
    {
        let bytes = partial.as_bytes();
        let is_windows_absolute = partial.starts_with("\\\\")
            || (bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'/' | b'\\'));
        if is_windows_absolute {
            return Err(RpcError::new(
                "Windows-style paths are only supported on Windows.",
            ));
        }
    }
    let expand_home = |value: &str| -> PathBuf {
        if value == "~" {
            home.to_path_buf()
        } else if let Some(rest) = value
            .strip_prefix("~/")
            .or_else(|| value.strip_prefix("~\\"))
        {
            home.join(rest)
        } else {
            PathBuf::from(value)
        }
    };
    let joined = if is_explicit_relative_path(partial) {
        let cwd = cwd.ok_or_else(|| {
            RpcError::new("Relative filesystem browse paths require a current project.")
        })?;
        let base = expand_home(cwd);
        let base = if base.is_absolute() {
            base
        } else {
            server_cwd.join(base)
        };
        base.join(partial)
    } else {
        let target = expand_home(partial);
        if target.is_absolute() {
            target
        } else {
            server_cwd.join(target)
        }
    };
    Ok(lexical_normalize(&joined))
}

pub async fn handle(state: Arc<AppState>, method: &str, payload: Value) -> Result<Value, RpcError> {
    handle_with_scope(state, method, payload, None).await
}

pub async fn handle_with_scope(
    state: Arc<AppState>,
    method: &str,
    payload: Value,
    client_scope: Option<String>,
) -> Result<Value, RpcError> {
    let scope_ref = client_scope.as_deref();
    match method {
        // --- Filesystem & Workspace ---
        "filesystem.browse" => {
            let partial = payload
                .get("partialPath")
                .or_else(|| payload.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    RpcError::with_code("Missing required field: partialPath", "INVALID_INPUT")
                })?;
            let base_cwd = payload
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let home = &state.config.home_dir;
            let resolved = resolve_browse_target(partial, base_cwd, home, &state.config.cwd)?;
            // Like a shell completion: a trailing separator (or bare `~`) lists the folder
            // itself; otherwise the last segment is a name prefix inside its parent.
            let ends_with_sep = partial.ends_with('/') || partial.ends_with('\\') || partial == "~";
            let (parent_dir, prefix) = match (ends_with_sep, resolved.parent()) {
                (false, Some(parent)) => (
                    parent.to_path_buf(),
                    resolved
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                ),
                _ => (resolved.clone(), String::new()),
            };
            let show_hidden = ends_with_sep || prefix.starts_with('.');
            let lower_prefix = prefix.to_lowercase();
            let rd = std::fs::read_dir(&parent_dir).map_err(|err| {
                RpcError::new(format!(
                    "Failed to browse filesystem: {}: {err}",
                    parent_dir.display()
                ))
            })?;
            let mut names: Vec<String> = rd
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !name.to_lowercase().starts_with(&lower_prefix)
                        || (!show_hidden && name.starts_with('.'))
                    {
                        return None;
                    }
                    // Follow symlinked folders; skip broken links and unreadable entries.
                    std::fs::metadata(entry.path())
                        .ok()
                        .filter(std::fs::Metadata::is_dir)
                        .map(|_| name)
                })
                .collect();
            names.sort_by(|a, b| {
                a.to_lowercase()
                    .cmp(&b.to_lowercase())
                    .then_with(|| a.cmp(b))
            });
            let entries: Vec<Value> = names
                .into_iter()
                .map(|name| {
                    let full_path = parent_dir.join(&name);
                    json!({
                        "isGitRepository": full_path.join(".git").exists(),
                        "fullPath": full_path.to_string_lossy(),
                        "name": name,
                    })
                })
                .collect();
            Ok(json!({
                "parentPath": parent_dir.to_string_lossy(),
                "entries": entries,
            }))
        }
        "projects.listDirectories" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel_prefix = payload
                .get("relativePath")
                .and_then(Value::as_str)
                .map(|s| s.trim_matches('/').trim_matches('\\'))
                .filter(|s| !s.is_empty());
            let max_depth = payload
                .get("depth")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .clamp(1, 6) as usize;
            let include_files = payload
                .get("includeFiles")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let include_hidden = payload
                .get("includeHidden")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let root = Path::new(cwd);
            let target_dir = match rel_prefix {
                Some(rel) => resolve_contained_path(root, rel).map_err(RpcError::new)?,
                None => root.to_path_buf(),
            };
            let mut entries: Vec<Value> = Vec::new();
            for entry in WalkDir::new(&target_dir)
                .max_depth(max_depth)
                .into_iter()
                .filter_entry(|e| {
                    if e.depth() == 0 {
                        return true;
                    }
                    let name = e.file_name().to_string_lossy();
                    include_hidden || name != ".git"
                })
                .flatten()
            {
                if entry.depth() == 0 {
                    continue;
                }
                let is_dir = entry.file_type().is_dir();
                if !is_dir && !include_files {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel.is_empty() {
                    continue;
                }
                let parent_path = Path::new(&rel)
                    .parent()
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .filter(|s| !s.is_empty());
                let mut obj = serde_json::Map::new();
                obj.insert("path".into(), json!(rel));
                obj.insert("name".into(), json!(name));
                obj.insert(
                    "kind".into(),
                    json!(if is_dir { "directory" } else { "file" }),
                );
                if let Some(pp) = parent_path {
                    obj.insert("parentPath".into(), json!(pp));
                }
                if is_dir {
                    let has_children = std::fs::read_dir(entry.path())
                        .ok()
                        .and_then(|mut rd| rd.next())
                        .is_some();
                    obj.insert("hasChildren".into(), json!(has_children));
                }
                entries.push(Value::Object(obj));
                if entries.len() >= 2000 {
                    break;
                }
            }
            entries.sort_by(|a, b| {
                let a_dir = a["kind"] == "directory";
                let b_dir = b["kind"] == "directory";
                b_dir
                    .cmp(&a_dir)
                    .then_with(|| a["path"].as_str().cmp(&b["path"].as_str()))
            });
            Ok(json!({ "entries": entries }))
        }
        "projects.searchEntries" => {
            let cwd = req_str(&payload, "cwd")?;
            let query = payload
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let limit = payload
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(200)
                .clamp(1, 200) as usize;
            let kind_filter = payload.get("kind").and_then(Value::as_str);
            let root = Path::new(cwd);
            let mut entries = Vec::new();
            let mut truncated = false;
            for entry in WalkDir::new(root)
                .max_depth(8)
                .into_iter()
                .filter_entry(|e| {
                    e.depth() == 0
                        || !e.file_type().is_dir()
                        || !is_ignored_dir(&e.file_name().to_string_lossy())
                })
                .flatten()
            {
                if entry.depth() == 0 {
                    continue;
                }
                let kind = if entry.file_type().is_dir() {
                    "directory"
                } else {
                    "file"
                };
                if kind_filter.is_some_and(|k| k != kind) {
                    continue;
                }
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel.is_empty() {
                    continue;
                }
                if query.is_empty() || rel.to_lowercase().contains(&query) {
                    if entries.len() >= limit {
                        truncated = true;
                        break;
                    }
                    let mut obj = json!({
                        "path": rel,
                        "kind": kind,
                    });
                    if let Some(pp) = Path::new(&rel)
                        .parent()
                        .map(|p| p.to_string_lossy().replace('\\', "/"))
                        .filter(|s| !s.is_empty())
                    {
                        obj["parentPath"] = Value::String(pp);
                    }
                    entries.push(obj);
                }
            }
            Ok(json!({ "entries": entries, "truncated": truncated }))
        }
        "projects.searchLocalEntries" => {
            let root_path = payload
                .get("rootPath")
                .or_else(|| payload.get("cwd"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    RpcError::with_code("Missing required field: rootPath", "INVALID_INPUT")
                })?
                .to_string();
            let query = normalize_local_search_query(
                payload.get("query").and_then(Value::as_str).unwrap_or(""),
            );
            let limit = payload
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(LOCAL_SEARCH_DEFAULT_LIMIT as u64)
                .clamp(1, LOCAL_SEARCH_DEFAULT_LIMIT as u64) as usize;
            let include_files = payload
                .get("includeFiles")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if query.is_empty() {
                return Ok(json!({ "entries": [], "truncated": false }));
            }
            let (entries, truncated) = tokio::task::spawn_blocking(move || {
                search_local_entries(Path::new(&root_path), &query, limit, include_files)
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "entries": entries, "truncated": truncated }))
        }
        "projects.searchContent" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let query = req_str(&payload, "query")?.to_lowercase();
            let limit = payload
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(100)
                .clamp(1, 100) as usize;
            let (matches, truncated) = tokio::task::spawn_blocking(move || {
                use std::io::{BufRead, BufReader};
                let root = Path::new(&cwd);
                let mut matches = Vec::new();
                for entry in WalkDir::new(root)
                    .max_depth(8)
                    .into_iter()
                    .filter_entry(|e| {
                        e.depth() == 0
                            || !e.file_type().is_dir()
                            || !is_ignored_dir(&e.file_name().to_string_lossy())
                    })
                    .flatten()
                {
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    if entry.metadata().map(|m| m.len()).unwrap_or(0) > 1_048_576 {
                        continue;
                    }
                    let Ok(file) = std::fs::File::open(entry.path()) else {
                        continue;
                    };
                    let rel = entry
                        .path()
                        .strip_prefix(root)
                        .unwrap_or(entry.path())
                        .to_string_lossy()
                        .replace('\\', "/");
                    for (idx, line_res) in BufReader::new(file).lines().enumerate() {
                        let Ok(line) = line_res else {
                            break;
                        };
                        if line.to_lowercase().contains(&query) {
                            matches.push(json!({
                                "path": rel,
                                "lineNumber": idx + 1,
                                "lineText": line.chars().take(1024).collect::<String>(),
                            }));
                            if matches.len() >= limit {
                                return (matches, true);
                            }
                        }
                    }
                }
                (matches, false)
            })
            .await
            .unwrap_or_default();
            Ok(json!({ "matches": matches, "truncated": truncated }))
        }
        "projects.readFile" => {
            let max_bytes = payload
                .get("maxBytes")
                .and_then(Value::as_u64)
                .map(|n| n.clamp(1, 1_000_000) as usize);
            let granted_target = payload
                .get("previewGrant")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|g| crate::http_native::lookup_local_file_preview_grant(&state, g));
            let (rel, target) = if let Some(gp) = granted_target {
                let rel_label = payload
                    .get("relativePath")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| {
                        gp.file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("file")
                            .to_string()
                    });
                (rel_label, gp)
            } else {
                let cwd = req_str(&payload, "cwd")?;
                let rel = req_str(&payload, "relativePath")?;
                let target = resolve_contained_path(Path::new(cwd), rel).map_err(RpcError::new)?;
                (rel.to_string(), target)
            };
            let raw_bytes = std::fs::read(&target)
                .map_err(|e| RpcError::new(format!("Failed to read {rel}: {e}")))?;
            let truncated = max_bytes.is_some_and(|limit| raw_bytes.len() > limit);
            let slice = match max_bytes {
                Some(limit) if raw_bytes.len() > limit => &raw_bytes[..limit],
                _ => &raw_bytes[..],
            };
            let has_bom = slice.starts_with(&[0xEF, 0xBB, 0xBF]);
            let encoding = if has_bom { "utf8-bom" } else { "utf8" };
            let text_bytes = if has_bom { &slice[3..] } else { slice };
            let contents = String::from_utf8_lossy(text_bytes).into_owned();
            let has_crlf = contents.contains("\r\n");
            let stripped_crlf = if has_crlf {
                contents.replace("\r\n", "")
            } else {
                contents.clone()
            };
            let has_lf = stripped_crlf.contains('\n');
            let has_cr = stripped_crlf.contains('\r');
            let line_ending = match (has_crlf, has_lf, has_cr) {
                (true, false, false) => "crlf",
                (false, true, false) => "lf",
                (false, false, true) => "cr",
                (false, false, false) => "lf",
                _ => "mixed",
            };
            let meta = std::fs::symlink_metadata(&target).ok();
            let symlink = meta.as_ref().is_some_and(|m| m.file_type().is_symlink());
            let version = file_version_sha256(&raw_bytes);
            Ok(json!({
                "relativePath": rel,
                "contents": contents,
                "truncated": truncated,
                "version": version,
                "encoding": encoding,
                "lineEnding": line_ending,
                "symlink": symlink,
            }))
        }
        "projects.writeFile" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel = req_str(&payload, "relativePath")?;
            let contents = payload
                .get("contents")
                .and_then(Value::as_str)
                .unwrap_or("");
            let expected_version = payload
                .get("expectedVersion")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let encoding = payload.get("encoding").and_then(Value::as_str);
            let line_ending = payload.get("lineEnding").and_then(Value::as_str);
            let target = resolve_contained_path(Path::new(cwd), rel).map_err(RpcError::new)?;
            if let Some(expected) = expected_version {
                match std::fs::read(&target) {
                    Ok(existing) => {
                        let actual = file_version_sha256(&existing);
                        if actual != expected {
                            return Err(RpcError::with_code(
                                "File changed on disk. Reload before saving.",
                                "WORKSPACE_FILE_WRITE_CONFLICT",
                            ));
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        return Err(RpcError::with_code(
                            "File was deleted on disk. Reload before saving.",
                            "WORKSPACE_FILE_DELETED",
                        ));
                    }
                    Err(_) => {}
                }
            }
            let normalized = match line_ending {
                Some("crlf") => contents
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .replace('\n', "\r\n"),
                Some("cr") => contents.replace("\r\n", "\n").replace('\n', "\r"),
                Some("lf") => contents.replace("\r\n", "\n").replace('\r', "\n"),
                _ => contents.to_string(),
            };
            let mut bytes = Vec::with_capacity(normalized.len() + 3);
            if encoding == Some("utf8-bom") {
                bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
            }
            bytes.extend_from_slice(normalized.as_bytes());
            if let Some(parent) = target.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(&target, &bytes)
                .map_err(|e| RpcError::new(format!("Failed to write {rel}: {e}")))?;
            let version = file_version_sha256(&bytes);
            Ok(json!({ "relativePath": rel, "version": version }))
        }
        "projects.createEntry" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel = req_str(&payload, "relativePath")?;
            let kind = payload
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("file");
            let target = resolve_contained_path(Path::new(cwd), rel).map_err(RpcError::new)?;
            if target.exists() || std::fs::symlink_metadata(&target).is_ok() {
                return Err(RpcError::with_code(
                    format!("Entry already exists: {rel}"),
                    "CONFLICT",
                ));
            }
            if kind == "directory" {
                std::fs::create_dir_all(&target).map_err(|e| RpcError::new(e.to_string()))?;
            } else {
                if let Some(parent) = target.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .map_err(|e| {
                        if e.kind() == std::io::ErrorKind::AlreadyExists {
                            RpcError::with_code(format!("Entry already exists: {rel}"), "CONFLICT")
                        } else {
                            RpcError::new(e.to_string())
                        }
                    })?;
            }
            Ok(json!({ "relativePath": rel }))
        }
        "projects.renameEntry" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel = req_str(&payload, "relativePath")?;
            let new_name = req_str(&payload, "newName")?;
            if new_name.contains('/') || new_name.contains('\\') || new_name == ".." {
                return Err(RpcError::new("Invalid newName."));
            }
            let root = Path::new(cwd);
            let src = resolve_contained_path(root, rel).map_err(RpcError::new)?;
            let kind = if std::fs::symlink_metadata(&src)
                .map(|m| m.is_dir())
                .unwrap_or(false)
            {
                "directory"
            } else {
                "file"
            };
            let dst = src.parent().unwrap_or(root).join(new_name);
            if dst.exists() {
                return Err(RpcError::with_code(
                    "Destination already exists.",
                    "CONFLICT",
                ));
            }
            std::fs::rename(&src, &dst).map_err(|e| RpcError::new(e.to_string()))?;
            let new_rel = dst
                .strip_prefix(std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()))
                .unwrap_or(&dst)
                .to_string_lossy()
                .replace('\\', "/");
            Ok(json!({ "relativePath": new_rel, "kind": kind }))
        }
        "projects.moveEntry" => {
            let cwd = req_str(&payload, "cwd")?;
            let src_rel =
                req_str(&payload, "relativePath").or_else(|_| req_str(&payload, "sourcePath"))?;
            let root = Path::new(cwd);
            let src = resolve_contained_path(root, src_rel).map_err(RpcError::new)?;
            let kind = if std::fs::symlink_metadata(&src)
                .map(|m| m.is_dir())
                .unwrap_or(false)
            {
                "directory"
            } else {
                "file"
            };
            let dst_rel = if let Some(dest_dir) =
                payload.get("destinationDirectory").and_then(Value::as_str)
            {
                let file_name = src
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .ok_or_else(|| RpcError::new("Invalid source entry."))?;
                let trimmed = dest_dir.trim().trim_matches('/');
                if trimmed.is_empty() {
                    file_name
                } else {
                    format!("{trimmed}/{file_name}")
                }
            } else {
                req_str(&payload, "destinationPath")
                    .or_else(|_| req_str(&payload, "targetPath"))?
                    .to_string()
            };
            let dst = resolve_contained_path(root, &dst_rel).map_err(RpcError::new)?;
            if dst.exists() {
                return Err(RpcError::with_code(
                    "Destination already exists.",
                    "CONFLICT",
                ));
            }
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::rename(&src, &dst).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "relativePath": dst_rel, "kind": kind }))
        }
        "projects.deleteEntry" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel = req_str(&payload, "relativePath")?;
            let target = resolve_contained_path(Path::new(cwd), rel).map_err(RpcError::new)?;
            let meta = std::fs::symlink_metadata(&target)
                .map_err(|_| RpcError::with_code(format!("Entry not found: {rel}"), "NOT_FOUND"))?;
            let is_dir = meta.is_dir() && !meta.file_type().is_symlink();
            let kind = if is_dir { "directory" } else { "file" };
            if is_dir {
                std::fs::remove_dir_all(&target).map_err(|e| RpcError::new(e.to_string()))?;
            } else {
                std::fs::remove_file(&target).map_err(|e| RpcError::new(e.to_string()))?;
            }
            Ok(json!({ "relativePath": rel, "kind": kind }))
        }
        "projects.discoverScripts" => {
            let cwd = req_str(&payload, "cwd")?;
            let max_depth = payload
                .get("depth")
                .or_else(|| payload.get("maxDepth"))
                .and_then(Value::as_u64)
                .unwrap_or(2)
                .clamp(0, 3) as usize;
            let root = Path::new(cwd);
            let mut targets = Vec::new();
            for entry in WalkDir::new(root)
                .max_depth(max_depth + 1)
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| {
                    if e.depth() == 0 {
                        return true;
                    }
                    let name = e.file_name().to_string_lossy();
                    !is_ignored_dir(&name)
                })
                .flatten()
            {
                if !entry.file_type().is_file() || entry.file_name() != "package.json" {
                    continue;
                }
                let pkg_path = entry.path();
                let Some(pkg_dir) = pkg_path.parent() else {
                    continue;
                };
                let rel_dir = pkg_dir
                    .strip_prefix(root)
                    .ok()
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                if let Ok(raw) = std::fs::read_to_string(pkg_path) {
                    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                        let pkg_name = val
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);
                        let scripts: Vec<Value> = val
                            .get("scripts")
                            .and_then(Value::as_object)
                            .map(|obj| {
                                obj.iter()
                                    .filter_map(|(name, cmd)| {
                                        let name_trimmed = name.trim();
                                        let cmd_trimmed = cmd.as_str()?.trim();
                                        if name_trimmed.is_empty() || cmd_trimmed.is_empty() {
                                            return None;
                                        }
                                        Some(json!({
                                            "name": name_trimmed,
                                            "command": cmd_trimmed,
                                        }))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        if !scripts.is_empty() {
                            let mut target = json!({
                                "cwd": pkg_dir.to_string_lossy(),
                                "relativePath": rel_dir,
                                "packageJsonPath": pkg_path.to_string_lossy(),
                                "scripts": scripts,
                            });
                            if let Some(name) = pkg_name {
                                target["packageName"] = Value::String(name);
                            }
                            targets.push(target);
                        }
                    }
                }
            }
            targets.sort_by(|a, b| {
                a["relativePath"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["relativePath"].as_str().unwrap_or(""))
            });
            Ok(json!({ "targets": targets }))
        }
        "projects.listDevServers" => {
            let cwd_filter = payload.get("cwd").and_then(Value::as_str);
            let servers = list_dev_servers_values(&state, cwd_filter).await;
            Ok(json!({ "servers": servers }))
        }
        "projects.runDevServer" => {
            let project_id = payload
                .get("projectId")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    RpcError::with_code("Missing required field: projectId", "INVALID_INPUT")
                })?
                .to_string();
            let cwd = req_str(&payload, "cwd")?.to_string();
            let command = req_str(&payload, "command")?.to_string();
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("dev-server")
                .to_string();
            let mut cmd = if cfg!(windows) {
                let mut c = no_window_cmd("cmd");
                c.args(["/C", &command]);
                c
            } else {
                let mut c = no_window_cmd("sh");
                c.args(["-lc", &command]);
                c
            };
            cmd.current_dir(&cwd)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            let gitlab_env = state.gitlab_auth.child_env_for_scope(scope_ref).await;
            for (k, v) in gitlab_env {
                cmd.env(k, v);
            }
            if let Some(env_map) = payload.get("env").and_then(Value::as_object) {
                for (k, v) in env_map {
                    if let Some(val) = v.as_str() {
                        cmd.env(k, val);
                    }
                }
            }
            #[cfg(windows)]
            cmd.creation_flags(0x0800_0000);
            let mut servers = state.dev_servers.lock().await;
            if let Some(prev) = servers.get_mut(&project_id) {
                prev.stop().await?;
            }
            let child = cmd
                .spawn()
                .map_err(|e| RpcError::new(format!("Failed to start dev server: {e}")))?;
            let pid = child.id();
            let started_at =
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            servers.insert(
                project_id.clone(),
                crate::DevServerProcess {
                    id: project_id.clone(),
                    name,
                    command: command.clone(),
                    cwd: cwd.clone(),
                    started_at: started_at.clone(),
                    child,
                },
            );
            drop(servers);
            // Watch for natural exit and emit a "removed" event so UI updates live.
            let state_watch = state.clone();
            let watch_project_id = project_id.clone();
            let watch_started_at = started_at.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let exited = {
                        let mut guard = state_watch.dev_servers.lock().await;
                        match guard.get_mut(&watch_project_id) {
                            Some(entry) if entry.started_at == watch_started_at => {
                                match entry.child.try_wait() {
                                    Ok(Some(_)) => {
                                        guard.remove(&watch_project_id);
                                        Some(true)
                                    }
                                    Ok(None) => Some(false),
                                    Err(_) => {
                                        guard.remove(&watch_project_id);
                                        Some(true)
                                    }
                                }
                            }
                            _ => None,
                        }
                    };
                    match exited {
                        Some(true) => {
                            let _ = state_watch.events.dev_servers.send(json!({
                                "type": "removed",
                                "projectId": watch_project_id,
                                "reason": "exited",
                            }));
                            break;
                        }
                        Some(false) => continue,
                        None => break,
                    }
                }
            });
            let server = json!({
                "projectId": project_id,
                "command": command,
                "cwd": cwd,
                "pid": pid,
                "startedAt": started_at,
                "status": "running",
            });
            let _ = state
                .events
                .dev_servers
                .send(json!({ "type": "upserted", "server": server }));
            Ok(json!({ "server": server }))
        }
        "projects.stopDevServer" => {
            let project_id = payload
                .get("projectId")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    RpcError::with_code("Missing required field: projectId", "INVALID_INPUT")
                })?;
            let mut guard = state.dev_servers.lock().await;
            if let Some(entry) = guard.get_mut(project_id) {
                entry.stop().await?;
                guard.remove(project_id);
                let _ = state.events.dev_servers.send(json!({
                    "type": "removed",
                    "projectId": project_id,
                    "reason": "stopped",
                }));
                Ok(json!({ "stopped": true }))
            } else {
                Ok(json!({ "stopped": false }))
            }
        }
        "projects.prewarmSearchIndex" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            tokio::task::spawn_blocking(move || {
                let _ = WalkDir::new(&cwd)
                    .max_depth(6)
                    .into_iter()
                    .filter_entry(|e| !is_ignored_dir(&e.file_name().to_string_lossy()))
                    .flatten()
                    .filter(|e| e.file_type().is_file())
                    .take(2000)
                    .count();
            });
            Ok(json!({ "started": true }))
        }
        "projects.resolveWorkspaceFileReferences" => {
            let cwd = req_str(&payload, "cwd")?;
            let root = Path::new(cwd);
            let refs: Vec<String> = payload
                .get("relativePaths")
                .or_else(|| payload.get("references"))
                .or_else(|| payload.get("paths"))
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mut resolved = Vec::with_capacity(refs.len());
            for r in refs {
                let matched = resolve_contained_path(root, &r)
                    .ok()
                    .filter(|p| p.exists())
                    .map(|p| {
                        let canon_root =
                            std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
                        p.strip_prefix(&canon_root)
                            .unwrap_or(&p)
                            .to_string_lossy()
                            .replace('\\', "/")
                    });
                resolved.push(matched.map(Value::String).unwrap_or(Value::Null));
            }
            Ok(json!({ "relativePaths": resolved }))
        }
        "projects.resolveOutOfRootFileReference" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel = req_str(&payload, "relativePath")?;
            let home_canon = std::fs::canonicalize(&state.config.home_dir)
                .unwrap_or_else(|_| state.config.home_dir.clone());
            let mut full_path: Option<String> = None;
            let mut cursor =
                std::fs::canonicalize(cwd).unwrap_or_else(|_| Path::new(cwd).to_path_buf());
            while let Some(parent) = cursor.parent() {
                if !parent.starts_with(&home_canon) && parent != home_canon {
                    break;
                }
                let candidate = parent.join(rel);
                if candidate.is_file() {
                    if let Ok(canon) = std::fs::canonicalize(&candidate) {
                        if canon.starts_with(&home_canon) {
                            full_path = Some(canon.to_string_lossy().into_owned());
                            break;
                        }
                    }
                }
                if parent == home_canon {
                    break;
                }
                cursor = parent.to_path_buf();
            }
            Ok(json!({ "fullPath": full_path }))
        }
        "projects.createLocalFilePreviewGrant" => {
            let raw_path = req_str(&payload, "path")?;
            let canon = std::fs::canonicalize(Path::new(raw_path)).map_err(|_| {
                RpcError::with_code(format!("Preview file not found: {raw_path}"), "NOT_FOUND")
            })?;
            if !canon.is_file() {
                return Err(RpcError::with_code(
                    "Preview target must be a file.",
                    "INVALID_INPUT",
                ));
            }
            let grant = uuid::Uuid::new_v4().to_string();
            let ttl = std::time::Duration::from_secs(120);
            if let Ok(mut grants) = state.local_file_preview_grants.lock() {
                let now = std::time::Instant::now();
                grants.retain(|_, (_, exp)| *exp > now);
                grants.insert(grant.clone(), (canon, now + ttl));
            }
            let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(120))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            Ok(json!({
                "grant": grant,
                "expiresAt": expires_at,
            }))
        }
        "projects.createHtmlPreviewGrant" => {
            let path = req_str(&payload, "path")?;
            let target = PathBuf::from(path);
            let canon = std::fs::canonicalize(&target).map_err(|_| {
                RpcError::with_code(format!("Preview file not found: {path}"), "NOT_FOUND")
            })?;
            if !canon.is_file() {
                return Err(RpcError::with_code(
                    "Preview target must be a file.",
                    "INVALID_INPUT",
                ));
            }
            let root_dir = canon
                .parent()
                .map(Path::to_path_buf)
                .ok_or_else(|| RpcError::new("Preview file has no parent directory."))?;
            let entry_name = canon
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "index.html".to_string());
            let grant = uuid::Uuid::new_v4().to_string();
            if let Ok(mut grants) = state.html_preview_grants.lock() {
                grants.insert(grant.clone(), (root_dir, entry_name.clone()));
            }
            Ok(json!({
                "grant": grant,
                "entryName": entry_name,
            }))
        }
        "shell.openInEditor" => {
            let target = payload
                .get("path")
                .or_else(|| payload.get("cwd"))
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("Missing path or cwd."))?;
            let editor = payload
                .get("editor")
                .and_then(Value::as_str)
                .unwrap_or("cursor");
            let bin = if cfg!(target_os = "windows") {
                match editor {
                    "vscode" | "code" => "code.cmd",
                    "cursor" => "cursor.cmd",
                    "windsurf" => "windsurf.cmd",
                    "zed" => "zed.exe",
                    _ => "cmd",
                }
            } else {
                match editor {
                    "vscode" | "code" => "code",
                    "cursor" => "cursor",
                    "zed" => "zed",
                    "windsurf" => "windsurf",
                    _ if cfg!(target_os = "macos") => "open",
                    _ => "xdg-open",
                }
            };
            let mut cmd = no_window_cmd(bin);
            if bin == "cmd" {
                cmd.args(["/C", "start", "", target]);
            } else {
                cmd.arg(target);
            }
            // The editor must outlive the server, which kills its own process tree on exit.
            #[cfg(windows)]
            cmd.creation_flags(
                0x0800_0000 | saint_providers::process_tree::detached_creation_flags(),
            );
            let _ = cmd.spawn();
            Ok(Value::Null)
        }

        // --- Git ---
        "git.status" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let result = tokio::task::spawn_blocking(move || {
                let cwd_path = Path::new(&cwd);
                let Ok(st) = saint_git::git_status(cwd_path) else {
                    return json!({
                        "isRepo": false,
                        "hasOriginRemote": false,
                        "isDefaultBranch": false,
                        "branch": Value::Null,
                        "hasWorkingTreeChanges": false,
                        "workingTree": { "files": [], "insertions": 0, "deletions": 0 },
                        "hasUpstream": false,
                        "upstreamBranch": Value::Null,
                        "configuredPrBaseBranch": Value::Null,
                        "aheadCount": 0,
                        "behindCount": 0,
                        "pr": Value::Null,
                    });
                };
                let has_origin = saint_git::git_has_origin_remote(cwd_path);
                let default_branch = saint_git::git_default_branch_name(cwd_path);
                let is_default_branch = match (&st.branch, &default_branch) {
                    (Some(b), Some(d)) => b == d,
                    (Some(b), None) => matches!(b.as_str(), "main" | "master"),
                    _ => false,
                };
                let per_file = if st.entries.is_empty() {
                    HashMap::new()
                } else {
                    saint_git::git_per_file_numstat(cwd_path)
                };
                let mut total_ins: u32 = 0;
                let mut total_del: u32 = 0;
                let files: Vec<Value> = st
                    .entries
                    .iter()
                    .map(|e| {
                        let (ins, del) = per_file.get(&e.path).copied().unwrap_or_else(|| {
                            if e.status == "untracked" {
                                let p = cwd_path.join(&e.path);
                                if let Ok(meta) = std::fs::metadata(&p) {
                                    if meta.is_file() && meta.len() <= 512 * 1024 {
                                        if let Ok(text) = std::fs::read_to_string(&p) {
                                            return (text.lines().count() as u32, 0);
                                        }
                                    }
                                }
                            }
                            (0, 0)
                        });
                        total_ins = total_ins.saturating_add(ins);
                        total_del = total_del.saturating_add(del);
                        json!({
                            "path": e.path,
                            "status": e.status,
                            "insertions": ins,
                            "deletions": del,
                        })
                    })
                    .collect();
                let has_changes = !files.is_empty();
                let configured_pr_base_branch = st
                    .branch
                    .as_deref()
                    .and_then(|b| saint_git::git_configured_pr_base_branch(cwd_path, b));
                json!({
                    "isRepo": true,
                    "hasOriginRemote": has_origin,
                    "isDefaultBranch": is_default_branch,
                    "branch": st.branch,
                    "hasWorkingTreeChanges": has_changes,
                    "workingTree": {
                        "files": files,
                        "insertions": total_ins,
                        "deletions": total_del,
                    },
                    "hasUpstream": st.upstream.is_some(),
                    "upstreamBranch": st.upstream,
                    "configuredPrBaseBranch": configured_pr_base_branch,
                    "aheadCount": st.ahead,
                    "behindCount": st.behind,
                    "pr": Value::Null,
                })
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(result)
        }
        "git.listBranches" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let result = tokio::task::spawn_blocking(move || {
                let cwd_path = Path::new(&cwd);
                if !saint_git::git_is_repo(cwd_path) {
                    return json!({
                        "branches": [],
                        "isRepo": false,
                        "hasOriginRemote": false,
                    });
                }
                let raw_branches =
                    saint_git::git_list_branches_detailed(cwd_path).unwrap_or_default();
                let branches: Vec<Value> = raw_branches
                    .into_iter()
                    .map(|b| {
                        let mut item = json!({
                            "name": b.name,
                            "current": b.current,
                            "isRemote": b.is_remote,
                            "isDefault": b.is_default,
                            "worktreePath": b.worktree_path,
                        });
                        if let Some(rn) = b.remote_name {
                            item["remoteName"] = Value::String(rn);
                        }
                        item
                    })
                    .collect();
                let has_origin = saint_git::git_has_origin_remote(cwd_path);
                json!({
                    "branches": branches,
                    "isRepo": true,
                    "hasOriginRemote": has_origin,
                })
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(result)
        }
        "git.init" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            saint_git::git_init(cwd).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(Value::Null)
        }
        "git.createBranch" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let branch = req_str(&payload, "branch")?.to_string();
            let start = payload
                .get("startPoint")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let publish = payload
                .get("publish")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let gitlab_env = state.gitlab_auth.child_env_for_scope(scope_ref).await;
            let cwd_c = cwd.clone();
            let branch_c = branch.clone();
            let res = tokio::task::spawn_blocking(move || -> Result<(), saint_git::GitError> {
                saint_git::git_create_branch(Path::new(&cwd_c), &branch_c, start.as_deref())?;
                if publish {
                    saint_git::git_publish_branch(Path::new(&cwd_c), &branch_c, Some(&gitlab_env))?;
                }
                Ok(())
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?;
            if let Err(err) = res {
                let msg = err.to_string();
                state.gitlab_auth.mark_expired_if_needed(scope_ref, &msg);
                return Err(RpcError::new(msg));
            }
            Ok(Value::Null)
        }
        "git.checkout" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let branch = req_str(&payload, "branch")?;
            checkout_branch(cwd, branch)?;
            Ok(Value::Null)
        }
        "git.pull" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let gitlab_env = state.gitlab_auth.child_env_for_scope(scope_ref).await;
            let res = tokio::task::spawn_blocking(move || {
                let cwd_path = Path::new(&cwd);
                let status = saint_git::git_status(cwd_path)
                    .map_err(|e| RpcError::exception("Error", e.to_string()))?;
                let invalid = |reason: &str| RpcError::exception("Error", format!(
                    "Git command failed in GitCore.pullCurrentBranch: git pull --ff-only ({cwd}) - {reason}"
                ));
                let branch = status.branch.ok_or_else(|| invalid("Cannot pull from detached HEAD."))?;
                let upstream = status.upstream.ok_or_else(|| {
                    invalid("Current branch has no upstream configured. Push with upstream first.")
                })?;
                let out = saint_git::git_pull_with_env(cwd_path, Some(&gitlab_env))
                    .map_err(|e| RpcError::exception("Error", e.to_string()))?;
                Ok::<_, RpcError>((branch, upstream, out))
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?;
            let (branch, upstream, out) = res.inspect_err(|err| {
                state.gitlab_auth.mark_expired_if_needed(scope_ref, &err.message);
            })?;
            let pull_status = if out.to_lowercase().contains("already up to date") {
                "skipped_up_to_date"
            } else {
                "pulled"
            };
            Ok(json!({
                "status": pull_status,
                "branch": branch,
                "upstreamBranch": upstream,
            }))
        }
        "git.stageFiles" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let paths: Vec<String> = payload
                .get("paths")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            saint_git::git_stage_files(cwd, &paths).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "ok": true }))
        }
        "git.unstageFiles" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let paths: Vec<String> = payload
                .get("paths")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            saint_git::git_unstage_files(cwd, &paths).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "ok": true }))
        }
        "git.readWorkingTreeDiff" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let scope = payload
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("workingTree")
                .to_string();
            let compare_ref = payload
                .get("compareRef")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let file_path = payload
                .get("filePath")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let diff = tokio::task::spawn_blocking(move || {
                saint_git::git_read_working_tree_diff_scoped(
                    Path::new(&cwd),
                    &scope,
                    compare_ref.as_deref(),
                    file_path.as_deref(),
                )
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|e| RpcError::new(e.to_string()))?;
            const MAX_DIFF_BYTES: usize = 2_000_000;
            let (patch, truncated) = if diff.len() > MAX_DIFF_BYTES {
                let mut end = MAX_DIFF_BYTES;
                while end > 0 && !diff.is_char_boundary(end) {
                    end -= 1;
                }
                (diff[..end].to_string(), true)
            } else {
                (diff, false)
            };
            Ok(json!({ "patch": patch, "truncated": truncated }))
        }
        "git.workingTreeDiffStats" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let scope = payload
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("workingTree")
                .to_string();
            let compare_ref = payload
                .get("compareRef")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let stats = tokio::task::spawn_blocking(move || {
                saint_git::git_working_tree_diff_stats_scoped(
                    Path::new(&cwd),
                    &scope,
                    compare_ref.as_deref(),
                )
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({
                "additions": stats.insertions,
                "deletions": stats.deletions,
                "fileCount": stats.files_changed,
            }))
        }
        "git.readFileAtRev" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let file_path = payload
                .get("filePath")
                .or_else(|| payload.get("relativePath"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::new("Missing required field: filePath"))?
                .to_string();
            let rev = payload
                .get("rev")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let base = payload
                .get("base")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let max_bytes = payload
                .get("maxBytes")
                .and_then(Value::as_u64)
                .map(|n| n.clamp(1, 1_000_000) as usize)
                .unwrap_or(1_000_000);
            let res = tokio::task::spawn_blocking(move || {
                saint_git::git_read_file_at_rev_detailed(
                    Path::new(&cwd),
                    rev.as_deref(),
                    base.as_deref(),
                    &file_path,
                )
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|e| match e {
                saint_git::GitError::CommandFailed { stderr, .. } => RpcError::new(stderr),
                other => RpcError::new(other.to_string()),
            })?;
            let (contents, truncated) = if res.contents.len() > max_bytes {
                let mut end = max_bytes;
                while end > 0 && !res.contents.is_char_boundary(end) {
                    end -= 1;
                }
                (res.contents[..end].to_string(), true)
            } else {
                (res.contents, false)
            };
            Ok(json!({
                "contents": contents,
                "resolvedRev": res.resolved_rev,
                "missing": res.missing,
                "truncated": truncated,
            }))
        }
        "git.listRecentCommits" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
            let raw_commits = saint_git::git_list_recent_commits(cwd, limit)
                .map_err(|e| RpcError::new(e.to_string()))?;
            let commits: Vec<Value> = raw_commits
                .into_iter()
                .map(|c| {
                    json!({
                        "sha": c.hash,
                        "shortSha": c.short_hash,
                        "subject": c.subject,
                        "committedAt": c.authored_at,
                    })
                })
                .collect();
            Ok(json!({ "commits": commits }))
        }
        "git.blameLine" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let rel = payload
                .get("filePath")
                .or_else(|| payload.get("relativePath"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    RpcError::with_code("Missing required field: filePath", "INVALID_INPUT")
                })?;
            let line = payload.get("line").and_then(Value::as_u64).unwrap_or(1) as u32;
            let rev = payload.get("rev").and_then(Value::as_str);
            let base = payload.get("base").and_then(Value::as_str);
            let raw = saint_git::git_blame_line_at_rev(cwd, rel, line, rev, base)
                .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(parse_git_blame_porcelain(&raw))
        }
        "git.stashInfo" => {
            let cwd = req_str(&payload, "cwd")?;
            let list_out = no_window_cmd("git")
                .args(["-C", cwd, "stash", "list", "-n", "1", "--format=%gd%x09%gs"])
                .output()
                .await
                .map_err(|e| RpcError::new(format!("Failed to execute git: {e}")))?;
            if !list_out.status.success() {
                return Err(RpcError::new("Failed to read stash."));
            }
            let stash_line = String::from_utf8_lossy(&list_out.stdout).trim().to_string();
            let (stash_ref, message) = match stash_line.split_once('\t') {
                Some((r, m)) => (r.trim().to_string(), m.trim().to_string()),
                None => (stash_line.clone(), stash_line),
            };
            if stash_ref.is_empty() || message.is_empty() {
                return Err(RpcError::with_code(
                    "No stash entry is available.",
                    "NOT_FOUND",
                ));
            }
            let branch = no_window_cmd("git")
                .args(["-C", cwd, "branch", "--show-current"])
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty());
            let files: Vec<String> = no_window_cmd("git")
                .args([
                    "-C",
                    cwd,
                    "stash",
                    "show",
                    "--include-untracked",
                    "--name-only",
                    &stash_ref,
                ])
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({
                "cwd": cwd,
                "branch": branch,
                "stashRef": stash_ref,
                "message": message,
                "files": files,
            }))
        }
        "git.stashDrop" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let stash_ref = payload.get("stashRef").and_then(Value::as_str);
            saint_git::git_stash_drop(cwd, stash_ref).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(Value::Null)
        }
        "git.stashAndCheckout" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let branch = req_str(&payload, "branch")?;
            if branch.starts_with('-') {
                return Err(RpcError::new("Invalid branch name."));
            }
            let marker = format!("saint-auto-stash-{}", uuid::Uuid::new_v4());
            saint_git::git_stash_push(cwd, Some(&marker))
                .map_err(|e| RpcError::new(e.to_string()))?;
            let stashes = || {
                saint_git::run_git_with_env(cwd, &["stash", "list", "--format=%H %gs"], None)
                    .map_err(|e| RpcError::new(e.to_string()))
            };
            let list = stashes()?;
            let created = list.lines().find(|line| line.ends_with(&marker));
            let checkout = checkout_branch(cwd, branch);
            // Restore on either branch. Never apply or drop a pre-existing stash.
            if let Some((hash, _)) = created.and_then(|line| line.split_once(' ')) {
                saint_git::run_git_with_env(cwd, &["stash", "apply", hash], None)
                    .map_err(|e| RpcError::new(format!("Could not restore changes. Stash {hash} retained: {e}")))?;
                if stashes()?.lines().next() == created {
                    saint_git::git_stash_drop(cwd, Some("stash@{0}"))
                        .map_err(|e| RpcError::new(e.to_string()))?;
                }
            }
            checkout?;
            Ok(Value::Null)
        }
        "git.createWorktree" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let branch = req_str(&payload, "branch")?;
            let new_branch_name = payload
                .get("newBranch")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let new_branch_bool = payload.get("newBranch").and_then(Value::as_bool);
            let wt_path = payload
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    default_worktree_path(
                        &state.config.worktrees_dir,
                        cwd,
                        new_branch_name.unwrap_or(branch),
                    )
                });
            if let Some(parent) = Path::new(&wt_path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let effective_branch = if let Some(nb) = new_branch_name {
                saint_git::git_create_worktree(cwd, &wt_path, nb, true, Some(branch))
                    .map_err(|e| RpcError::new(e.to_string()))?;
                nb.to_string()
            } else {
                let create_new = new_branch_bool.unwrap_or(false);
                saint_git::git_create_worktree(cwd, &wt_path, branch, create_new, None)
                    .map_err(|e| RpcError::new(e.to_string()))?;
                branch.to_string()
            };
            Ok(json!({ "worktree": { "path": wt_path, "branch": effective_branch } }))
        }
        "git.removeWorktree" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let wt_path = req_str(&payload, "path")?;
            let force = payload
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reclaim_temp = payload
                .get("reclaimTemporaryBranch")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            crate::managed_worktrees::remove_worktree_for_rpc(
                &state,
                cwd,
                wt_path,
                force,
                reclaim_temp,
                payload.get("archiveCleanup").filter(|v| v.is_object()),
            )
            .await
            .map_err(RpcError::new)?;
            Ok(Value::Null)
        }
        "git.removeIndexLock" => {
            let cwd = Path::new(req_str(&payload, "cwd")?);
            let _ =
                saint_git::git_remove_index_lock(cwd).map_err(|e| RpcError::new(e.to_string()))?;
            Ok(Value::Null)
        }
        "git.handoffThread" => {
            let thread_id = req_str(&payload, "threadId")?.to_string();
            let cwd = req_str(&payload, "cwd")?.to_string();
            let target_mode = req_str(&payload, "targetMode")?.to_string();
            let current_branch = payload
                .get("currentBranch")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let existing_wt = payload
                .get("worktreePath")
                .and_then(Value::as_str)
                .filter(|path| !path.trim().is_empty())
                .map(ToString::to_string);
            if target_mode == "local" && existing_wt.is_none() {
                return Err(RpcError::exception("Error", "Git manager failed in handoffThread: Cannot hand off to Local because this thread does not have a materialized worktree."));
            }
            let assoc_wt = payload
                .get("associatedWorktreePath")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let assoc_branch = payload
                .get("associatedWorktreeBranch")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let assoc_ref = payload
                .get("associatedWorktreeRef")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let preferred_local_branch = payload
                .get("preferredLocalBranch")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let preferred_base = payload
                .get("preferredWorktreeBaseBranch")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let preferred_wt_name = payload
                .get("preferredNewWorktreeName")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let command_id = payload
                .get("commandId")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("handoff-{}", uuid::Uuid::new_v4()));
            if let Some(db_mutex) = &state.db {
                if let Ok(db) = db_mutex.lock() {
                    if let Ok(Some((phase, _, Some(res_json)))) =
                        db.get_git_handoff_operation(&command_id)
                    {
                        if phase == "completed" {
                            if let Ok(val) = serde_json::from_str::<Value>(&res_json) {
                                return Ok(val);
                            }
                        }
                    }
                    let _ = db.upsert_git_handoff_operation(
                        &command_id,
                        &thread_id,
                        &payload.to_string(),
                        "pending",
                        None,
                    );
                }
            }
            let worktrees_dir = state.config.worktrees_dir.clone();

            let target_mode_for_task = target_mode.clone();
            let (
                out_branch,
                out_wt,
                out_assoc_wt,
                out_assoc_branch,
                out_assoc_ref,
                transferred,
                conflicts,
                message,
            ) = tokio::task::spawn_blocking(move || -> Result<_, RpcError> {
                let root = Path::new(&cwd);
                if target_mode_for_task == "worktree" {
                    // Reuse existing associated worktree if present on disk, otherwise create one.
                    if let Some(ref existing) = assoc_wt {
                        if Path::new(existing).is_dir() {
                            let br = saint_git::git_status(Path::new(existing))
                                .ok()
                                .and_then(|s| s.branch)
                                .or_else(|| assoc_branch.clone())
                                .or_else(|| current_branch.clone());
                            return Ok((
                                br.clone(),
                                Some(existing.clone()),
                                Some(existing.clone()),
                                br,
                                assoc_ref.clone(),
                                false,
                                false,
                                None::<String>,
                            ));
                        }
                    }
                    let base_ref = preferred_base
                        .clone()
                        .or_else(|| current_branch.clone())
                        .or_else(|| saint_git::git_status(root).ok().and_then(|s| s.branch))
                        .unwrap_or_else(|| "HEAD".to_string());
                    let short = &uuid::Uuid::new_v4().to_string()[..8];
                    let slug = preferred_wt_name
                        .as_deref()
                        .map(sanitize_branch_slug)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("thread-{short}"));
                    let new_branch = format!("saint/{slug}");
                    let wt_path = default_worktree_path(&worktrees_dir, root, &slug);
                    if let Some(parent) = Path::new(&wt_path).parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    saint_git::git_create_detached_worktree(
                        root,
                        &wt_path,
                        &base_ref,
                        Some(&new_branch),
                        None,
                    )
                    .map_err(|e| RpcError::new(e.to_string()))?;
                    let transferred = copy_working_tree_changes(root, Path::new(&wt_path));
                    let head_sha = saint_git::git_current_head_sha(Path::new(&wt_path));
                    Ok((
                        Some(new_branch.clone()),
                        Some(wt_path.clone()),
                        Some(wt_path),
                        Some(new_branch),
                        head_sha,
                        transferred,
                        false,
                        None,
                    ))
                } else {
                    // Target mode: local checkout in project root.
                    let source_wt = existing_wt.as_deref().or(assoc_wt.as_deref());
                    let mut transferred = false;
                    let mut conflicts = false;
                    if let Some(src) = source_wt {
                        if Path::new(src).is_dir() && Path::new(src) != root {
                            transferred = copy_working_tree_changes(Path::new(src), root);
                            if let Ok(st) = saint_git::git_status(root) {
                                conflicts = st.entries.iter().any(|e| e.status.contains('U'));
                            }
                        }
                    }
                    let target_branch = preferred_local_branch
                        .or_else(|| saint_git::git_status(root).ok().and_then(|s| s.branch))
                        .or(current_branch);
                    if let Some(ref br) = target_branch {
                        let cur = saint_git::git_status(root).ok().and_then(|s| s.branch);
                        if cur.as_deref() != Some(br.as_str()) {
                            let _ = saint_git::git_checkout(root, br);
                        }
                    }
                    Ok((
                        target_branch,
                        None,
                        assoc_wt,
                        assoc_branch,
                        assoc_ref,
                        transferred,
                        conflicts,
                        None,
                    ))
                }
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))??;

            if let Some(db_mutex) = &state.db {
                if let Ok(db) = db_mutex.lock() {
                    let _ = db.upsert_git_handoff_operation(
                        &command_id,
                        &thread_id,
                        &payload.to_string(),
                        "git_applied",
                        None,
                    );
                }
            }
            let _ = crate::rpc::orchestration::dispatch_command(
                state.clone(),
                json!({
                    "type": "thread.meta.update",
                    "threadId": thread_id,
                    "branch": out_branch,
                    "worktreePath": out_wt,
                    "envMode": target_mode,
                }),
            )
            .await;
            let result_val = json!({
                "targetMode": target_mode,
                "branch": out_branch,
                "worktreePath": out_wt,
                "associatedWorktreePath": out_assoc_wt,
                "associatedWorktreeBranch": out_assoc_branch,
                "associatedWorktreeRef": out_assoc_ref,
                "changesTransferred": transferred,
                "conflictsDetected": conflicts,
                "message": message,
            });
            if let Some(db_mutex) = &state.db {
                if let Ok(db) = db_mutex.lock() {
                    let _ = db.upsert_git_handoff_operation(
                        &command_id,
                        &thread_id,
                        &payload.to_string(),
                        "completed",
                        Some(&result_val.to_string()),
                    );
                }
            }
            Ok(result_val)
        }
        "git.preparePullRequestThread" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let reference = req_str(&payload, "reference")?.to_string();
            let mode = payload
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("worktree")
                .to_string();
            let gitlab_env = state.gitlab_auth.child_env_for_scope(scope_ref).await;
            let pr_raw = fetch_gh_pr_view(&cwd, Some(&reference), &gitlab_env).await?;
            let pr_obj = map_gh_resolved_pr(&pr_raw);
            let pr_number = pr_raw["number"].as_u64().unwrap_or(1);
            let head_branch = pr_raw["headRefName"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("pr-{pr_number}"));

            let home_dir = state.config.home_dir.clone();
            let head_c = head_branch.clone();
            let cwd_c = cwd.clone();
            let wt_path =
                tokio::task::spawn_blocking(move || -> Result<Option<String>, RpcError> {
                    let root = Path::new(&cwd_c);
                    let fetch_spec = format!("pull/{pr_number}/head:{head_c}");
                    let _ = saint_git::run_git_with_env(
                        root,
                        &["fetch", "origin", &fetch_spec],
                        Some(&gitlab_env),
                    );
                    if mode == "worktree" {
                        let wt = default_worktree_path(
                            &home_dir,
                            root,
                            &format!("pr-{pr_number}-{}", sanitize_branch_slug(&head_c)),
                        );
                        if let Some(parent) = Path::new(&wt).parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        saint_git::git_create_worktree(root, &wt, &head_c, false, None)
                            .or_else(|_| {
                                saint_git::git_create_detached_worktree(
                                    root,
                                    &wt,
                                    "FETCH_HEAD",
                                    Some(&format!("saint/pr-{pr_number}")),
                                    Some(&gitlab_env),
                                )
                            })
                            .map_err(|e| RpcError::new(e.to_string()))?;
                        Ok(Some(wt))
                    } else {
                        saint_git::git_checkout(root, &head_c)
                            .map_err(|e| RpcError::new(e.to_string()))?;
                        Ok(None)
                    }
                })
                .await
                .map_err(|e| RpcError::new(e.to_string()))??;

            Ok(json!({
                "pullRequest": pr_obj,
                "branch": head_branch,
                "worktreePath": wt_path,
            }))
        }
        "git.githubRepository" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let parsed = github_origin(&cwd).await;
            let repositories: Vec<Value> = parsed.iter().cloned().collect();
            Ok(json!({
                "repository": parsed.unwrap_or(Value::Null),
                "repositories": repositories,
            }))
        }
        "git.resolvePullRequest" | "git.pullRequestSnapshot" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let pr_ref = payload
                .get("reference")
                .or_else(|| payload.get("branch"))
                .and_then(Value::as_str);
            let gitlab_env = state.gitlab_auth.child_env_for_scope(scope_ref).await;
            let raw = fetch_gh_pr_view(&cwd, pr_ref, &gitlab_env)
                .await
                .map_err(|err| RpcError::exception("Error", err.message))?;
            let pr_obj = map_gh_resolved_pr(&raw);
            if method == "git.resolvePullRequest" {
                Ok(json!({ "pullRequest": pr_obj }))
            } else {
                let checks: Vec<Value> = raw["statusCheckRollup"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .map(|c| {
                                let conclusion = c["conclusion"]
                                    .as_str()
                                    .or_else(|| c["state"].as_str())
                                    .unwrap_or("PENDING");
                                let mapped = match conclusion {
                                    "SUCCESS" => "success",
                                    "FAILURE" | "ERROR" | "TIMED_OUT" => "failure",
                                    "SKIPPED" => "skipped",
                                    "NEUTRAL" => "neutral",
                                    "CANCELLED" => "cancelled",
                                    _ => "pending",
                                };
                                json!({
                                    "name": c["name"].as_str().or_else(|| c["context"].as_str()).unwrap_or("check"),
                                    "status": mapped,
                                    "url": c["detailsUrl"].as_str().or_else(|| c["targetUrl"].as_str()),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(json!({
                    "pullRequest": pr_obj,
                    "checks": checks,
                    "comments": [],
                    "commentsTruncated": false,
                    "commentsError": Value::Null,
                }))
            }
        }
        "git.summarizeDiff" => super::text_generation::generate(&state, method, &payload).await,

        // --- GitLab Auth / GitHub Inbox / Pull Requests ---
        "gitLabAuth.status" => Ok(state.gitlab_auth.status(scope_ref).await),
        "gitLabAuth.startLogin" => {
            let gitlab_url = payload
                .get("gitlabUrl")
                .or_else(|| payload.get("hostname"))
                .and_then(Value::as_str);
            Ok(state
                .gitlab_auth
                .start_login(scope_ref, gitlab_url, Some(&state.events.gitlab_auth))
                .await)
        }
        "gitLabAuth.cancelLogin" => Ok(state
            .gitlab_auth
            .cancel_login(scope_ref, Some(&state.events.gitlab_auth))
            .await),
        "gitLabAuth.logout" => Ok(state
            .gitlab_auth
            .logout(scope_ref, Some(&state.events.gitlab_auth))
            .await),
        "githubInbox.list" => {
            let result = handle_github_inbox_list(&state, &payload).await?;
            Ok(github_inbox_for_client(&state, scope_ref, result))
        }
        "githubInbox.issueDetail" => handle_github_issue_detail(&state, &payload).await,
        "githubInbox.issueComment" => handle_github_issue_comment(&state, &payload).await,
        "pullRequests.detail" => handle_pull_request_detail(&state, &payload).await,
        "pullRequests.diff" => handle_pull_request_diff(&state, &payload).await,
        "pullRequests.action" => handle_pull_request_action(&state, &payload).await,
        "pullRequests.comment" => handle_pull_request_comment(&state, &payload).await,
        "pullRequests.setPinned" => {
            let project_id = req_str(&payload, "projectId")?;
            let number = payload
                .get("number")
                .and_then(Value::as_i64)
                .filter(|&n| n > 0)
                .ok_or_else(|| {
                    RpcError::with_code("Missing required field: number", "INVALID_INPUT")
                })?;
            let is_pinned = payload
                .get("isPinned")
                .and_then(Value::as_bool)
                .ok_or_else(|| RpcError::with_code("Missing isPinned.", "INVALID_INPUT"))?;
            let db = state
                .db
                .as_ref()
                .ok_or_else(|| RpcError::new("Saint database unavailable."))?;
            let repository = project_repository(&state, &payload, is_pinned).await?;
            db.lock()
                .map_err(|_| RpcError::new("Saint database unavailable."))?
                .set_pull_request_pin(project_id, &repository, number, is_pinned)
                .map_err(|e| RpcError::new(format!("Failed to persist pin: {e}")))?;
            Ok(json!({
                "projectId": project_id,
                "repository": repository,
                "number": number,
                "isPinned": is_pinned,
            }))
        }
        "pullRequests.getAutoFix" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(db_mutex) = &state.db else {
                return Err(RpcError::new("Auto-fix state needs the Saint database."));
            };
            let db = db_mutex
                .lock()
                .map_err(|_| RpcError::new("Saint database is unavailable."))?;
            let states = db
                .list_pull_request_auto_fix_json(thread_id)
                .map_err(|error| {
                    RpcError::new(format!("Failed to read auto-fix state: {error}"))
                })?;
            Ok(json!({ "states": states }))
        }
        "pullRequests.setAutoFix" => crate::pr_auto_fix::set_auto_fix(&state, payload).await,
        other => Err(RpcError::with_code(
            format!("Unsupported project/git RPC: {other}"),
            "METHOD_NOT_FOUND",
        )),
    }
}

fn parse_git_blame_porcelain(raw: &str) -> Value {
    let mut sha = String::new();
    let mut author = String::new();
    let mut author_email = String::new();
    let mut author_time = String::new();
    let mut summary = String::new();
    for (idx, line) in raw.lines().enumerate() {
        if idx == 0 {
            if let Some(first) = line.split_whitespace().next() {
                sha = first.to_string();
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("author ") {
            author = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("author-mail ") {
            author_email = rest.trim().trim_matches(['<', '>']).to_string();
        } else if let Some(rest) = line.strip_prefix("author-time ") {
            if let Ok(secs) = rest.trim().parse::<i64>() {
                if let Some(dt) = chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0) {
                    author_time = dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                }
            }
        } else if let Some(rest) = line.strip_prefix("summary ") {
            summary = rest.trim().to_string();
        }
    }
    let uncommitted = sha.is_empty() || sha.bytes().all(|b| b == b'0');
    let short_sha = if sha.len() >= 7 {
        sha[..7].to_string()
    } else {
        sha.clone()
    };
    json!({
        "sha": sha,
        "shortSha": short_sha,
        "author": author,
        "authorEmail": author_email,
        "authorTime": author_time,
        "summary": summary,
        "uncommitted": uncommitted,
    })
}

async fn github_origin(cwd: &str) -> Option<Value> {
    // --get-url expands insteadOf locally, without contacting the remote.
    let output = tokio::time::timeout(
        Duration::from_secs(3),
        no_window_cmd("git")
            .args(["-C", cwd, "ls-remote", "--get-url", "origin"])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_github_remote(String::from_utf8_lossy(&output.stdout).trim())
}

fn parse_github_remote(remote: &str) -> Option<Value> {
    let trimmed = remote.trim().trim_end_matches(".git");
    let slug = if let Some(rest) = trimmed.strip_prefix("git@github.com:") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("https://github.com/") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("http://github.com/") {
        rest
    } else {
        trimmed.strip_prefix("ssh://git@github.com/")?
    };
    let slug = slug.trim_matches('/');
    if slug.split('/').count() < 2 {
        return None;
    }
    Some(json!({
        "nameWithOwner": slug,
        "url": format!("https://github.com/{slug}"),
    }))
}

pub async fn list_dev_servers_values(state: &AppState, cwd_filter: Option<&str>) -> Vec<Value> {
    let mut guard = state.dev_servers.lock().await;
    let mut dead = Vec::new();
    let mut servers = Vec::new();
    for (id, proc_entry) in guard.iter_mut() {
        if let Ok(Some(_)) = proc_entry.child.try_wait() {
            dead.push(id.clone());
            continue;
        }
        if cwd_filter.is_none() || cwd_filter == Some(proc_entry.cwd.as_str()) {
            servers.push(json!({
                "projectId": proc_entry.id,
                "command": proc_entry.command,
                "cwd": proc_entry.cwd,
                "pid": proc_entry.child.id(),
                "startedAt": proc_entry.started_at,
                "status": "running",
            }));
        }
    }
    for id in dead {
        guard.remove(&id);
    }
    servers
}

// ---------------------------------------------------------------------------
// Streaming RPC handlers (`projects.subscribeFileChange`,
// `projects.subscribeWorkspaceChange`, `projects.provisionFromGitHub`,
// `git.runStackedAction`, `git.createDetachedWorktree`)
// ---------------------------------------------------------------------------

pub fn handle_stream(
    state: Arc<AppState>,
    method: &str,
    payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
    client_scope: Option<String>,
) -> RpcOutcome {
    match method {
        "projects.subscribeFileChange" => {
            let handle = tokio::spawn(async move {
                run_watch_file_stream(payload, request_id, out_tx).await;
            });
            RpcOutcome::Stream(handle)
        }
        "projects.subscribeWorkspaceChange" => {
            let handle = tokio::spawn(async move {
                run_watch_workspace_stream(payload, request_id, out_tx).await;
            });
            RpcOutcome::Stream(handle)
        }
        "git.runStackedAction" => {
            let handle = tokio::spawn(async move {
                run_stacked_action_stream(state, payload, request_id, out_tx, client_scope).await;
            });
            RpcOutcome::Stream(handle)
        }
        "git.createDetachedWorktree" => {
            let handle = tokio::spawn(async move {
                run_create_detached_worktree_stream(
                    state,
                    payload,
                    request_id,
                    out_tx,
                    client_scope,
                )
                .await;
            });
            RpcOutcome::Stream(handle)
        }
        "projects.provisionFromGitHub" => {
            let handle = tokio::spawn(async move {
                run_provision_github_stream(state, payload, request_id, out_tx, client_scope).await;
            });
            RpcOutcome::Stream(handle)
        }
        other => RpcOutcome::Unary(Err(RpcError::with_code(
            format!("Unsupported project/git stream RPC: {other}"),
            "METHOD_NOT_FOUND",
        ))),
    }
}

fn file_fingerprint(path: &Path) -> Option<(u128, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    Some((mtime_ms, meta.len()))
}

async fn run_watch_file_stream(payload: Value, request_id: String, out_tx: mpsc::Sender<String>) {
    let Ok(cwd) = req_str(&payload, "cwd") else {
        let _ = out_tx
            .send(encode_exit_err(
                &request_id,
                &RpcError::with_code("Missing required field: cwd", "INVALID_INPUT"),
            ))
            .await;
        return;
    };
    let Ok(rel) = req_str(&payload, "relativePath") else {
        let _ = out_tx
            .send(encode_exit_err(
                &request_id,
                &RpcError::with_code("Missing required field: relativePath", "INVALID_INPUT"),
            ))
            .await;
        return;
    };
    let target = match resolve_contained_path(Path::new(cwd), rel) {
        Ok(p) => p,
        Err(msg) => {
            let _ = out_tx
                .send(encode_exit_err(&request_id, &RpcError::new(msg)))
                .await;
            return;
        }
    };
    let rel_owned = rel.to_string();
    // Emit the initial changed/deleted state, including when the file is absent.
    let mut prev = None;
    let mut interval = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            _ = out_tx.closed() => break,
            _ = interval.tick() => {
                let current = file_fingerprint(&target);
                if Some(current) != prev {
                    let event = match current {
                        Some((mtime_ms, _)) => json!({
                            "type": "changed",
                            "relativePath": rel_owned,
                            "mtimeMs": mtime_ms as f64,
                        }),
                        None => json!({
                            "type": "deleted",
                            "relativePath": rel_owned,
                        }),
                    };
                    prev = Some(current);
                    if out_tx.send(encode_chunk(&request_id, event)).await.is_err() {
                        break;
                    }
                }
            }
        }
    }
}

fn dir_fingerprint(path: &Path) -> Vec<(String, u128, u64)> {
    let mut items = Vec::new();
    if let Ok(rd) = std::fs::read_dir(path) {
        for entry in rd.flatten().take(500) {
            let name = entry.file_name().to_string_lossy().to_string();
            let meta = entry.metadata().ok();
            let mtime = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let len = meta.map(|m| m.len()).unwrap_or(0);
            items.push((name, mtime, len));
        }
    }
    items.sort();
    items
}

fn git_meta_fingerprint(cwd: &Path) -> Vec<(String, u128, u64)> {
    let dot_git = cwd.join(".git");
    if !dot_git.exists() {
        return Vec::new();
    }
    let git_dir = if dot_git.is_file() {
        // Worktrees store a `.git` file containing `gitdir: <path>`.
        std::fs::read_to_string(&dot_git)
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.trim().strip_prefix("gitdir:").map(str::trim))
                    .map(|rel| {
                        let p = PathBuf::from(rel);
                        if p.is_absolute() {
                            p
                        } else {
                            cwd.join(p)
                        }
                    })
            })
            .unwrap_or(dot_git)
    } else {
        dot_git
    };
    let mut out = Vec::new();
    for rel in ["HEAD", "index", "packed-refs", "FETCH_HEAD", "MERGE_HEAD"] {
        let p = git_dir.join(rel);
        if let Some((mt, len)) = file_fingerprint(&p) {
            out.push((rel.to_string(), mt, len));
        }
    }
    let refs_heads = git_dir.join("refs").join("heads");
    for (name, mt, len) in dir_fingerprint(&refs_heads) {
        out.push((format!("refs/heads/{name}"), mt, len));
    }
    out
}

async fn run_watch_workspace_stream(
    payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
) {
    let Ok(cwd_str) = req_str(&payload, "cwd") else {
        let _ = out_tx
            .send(encode_exit_err(
                &request_id,
                &RpcError::with_code("Missing required field: cwd", "INVALID_INPUT"),
            ))
            .await;
        return;
    };
    let cwd_owned = cwd_str.to_string();
    let cwd_path = PathBuf::from(&cwd_owned);
    let dirs: Vec<String> = payload
        .get("directories")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().trim_matches('/').to_string())
                .collect()
        })
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| vec![String::new()]);
    let watch_git = payload
        .get("watchGit")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let mut prev_dirs: Vec<Vec<(String, u128, u64)>> = dirs
        .iter()
        .map(|rel| {
            let p = if rel.is_empty() {
                cwd_path.clone()
            } else {
                cwd_path.join(rel)
            };
            dir_fingerprint(&p)
        })
        .collect();
    let mut prev_git = if watch_git {
        git_meta_fingerprint(&cwd_path)
    } else {
        Vec::new()
    };

    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.tick().await;
    loop {
        tokio::select! {
            _ = out_tx.closed() => break,
            _ = interval.tick() => {
                let mut changed_dirs = Vec::new();
                for (idx, rel) in dirs.iter().enumerate() {
                    let p = if rel.is_empty() {
                        cwd_path.clone()
                    } else {
                        cwd_path.join(rel)
                    };
                    let cur = dir_fingerprint(&p);
                    if cur != prev_dirs[idx] {
                        prev_dirs[idx] = cur;
                        changed_dirs.push(rel.clone());
                    }
                }
                let git_changed = if watch_git {
                    let cur_git = git_meta_fingerprint(&cwd_path);
                    if cur_git != prev_git {
                        prev_git = cur_git;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !changed_dirs.is_empty() || git_changed {
                    let ts_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as f64)
                        .unwrap_or(0.0);
                    let ev = json!({
                        "type": "changed",
                        "cwd": cwd_owned,
                        "directories": changed_dirs,
                        "gitChanged": git_changed,
                        "timestampMs": ts_ms,
                    });
                    if out_tx.send(encode_chunk(&request_id, ev)).await.is_err() {
                        break;
                    }
                }
            }
        }
    }
}

async fn run_stacked_action_stream(
    state: Arc<AppState>,
    payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
    client_scope: Option<String>,
) {
    let scope_ref = client_scope.as_deref();
    let action_id = payload
        .get("actionId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let Ok(cwd_str) = req_str(&payload, "cwd") else {
        let _ = out_tx
            .send(encode_exit_err(
                &request_id,
                &RpcError::with_code("Missing required field: cwd", "INVALID_INPUT"),
            ))
            .await;
        return;
    };
    let cwd = cwd_str.to_string();
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("commit")
        .to_string();
    let feature_branch = payload
        .get("featureBranch")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let commit_message = payload
        .get("commitMessage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let file_paths: Vec<String> = payload
        .get("filePaths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let pr_title_override = payload
        .get("prTitle")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let pr_body_override = payload
        .get("prBody")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let pr_draft = payload
        .get("prDraft")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let wants_commit = matches!(action.as_str(), "commit" | "commit_push" | "commit_push_pr");
    let wants_push = matches!(
        action.as_str(),
        "push" | "commit_push" | "create_pr" | "commit_push_pr"
    );
    let wants_pr = matches!(action.as_str(), "create_pr" | "commit_push_pr");

    // A failed status read is a preflight failure, before any phase can mutate the checkout.
    let checkout = cwd.clone();
    let status = tokio::task::spawn_blocking(move || {
        saint_git::git_status(Path::new(&checkout)).map_err(|error| match error {
            saint_git::GitError::CommandFailed { stderr, .. } => stderr,
            other => other.to_string(),
        })
    })
    .await
    .unwrap_or_else(|error| Err(error.to_string()));
    let initial = match status {
        Ok(status) => status,
        Err(detail) => {
            let command = format!("git {}", saint_git::STATUS_ARGS.join(" "));
            let operation = "GitCore.readActionStatus";
            let message =
                format!("Git command failed in {operation}: {command} ({cwd}) - {detail}");
            let _ = out_tx
                .send(encode_chunk(
                    &request_id,
                    json!({
                        "actionId":action_id,"cwd":cwd,"action":action,
                        "kind":"action_failed","phase":null,"message":message
                    }),
                ))
                .await;
            let error = RpcError::new("Git action failed").with_extra_field("cause",json!({
                "_id":"Cause","failures":[{"_tag":"Fail","error":{
                    "_tag":"GitCommandError","command":command,"cwd":cwd,"detail":detail,"operation":operation
                }}]
            }));
            let _ = out_tx.send(encode_exit_err(&request_id, &error)).await;
            return;
        }
    };

    let mut phases: Vec<&str> = Vec::new();
    if feature_branch {
        phases.push("branch");
    }
    if wants_commit {
        phases.push("commit");
    }
    if wants_push {
        phases.push("push");
    }
    if wants_pr {
        phases.push("pr");
    }

    let _ = out_tx
        .send(encode_chunk(
            &request_id,
            json!({
                "actionId": action_id,
                "cwd": cwd,
                "action": action,
                "kind": "action_started",
                "phases": phases,
            }),
        ))
        .await;

    let gitlab_env = state.gitlab_auth.child_env_for_scope(scope_ref).await;

    let mut branch_result = json!({ "status": "skipped_not_requested" });
    let mut commit_result = json!({ "status": "skipped_not_requested" });
    let mut push_result = json!({ "status": "skipped_not_requested" });
    let mut pr_result = json!({ "status": "skipped_not_requested" });

    // Phase 1: optional feature branch creation
    if feature_branch {
        let _ = out_tx
            .send(encode_chunk(
                &request_id,
                json!({
                    "actionId": action_id,
                    "cwd": cwd,
                    "action": action,
                    "kind": "phase_started",
                    "phase": "branch",
                    "label": "Creating feature branch",
                }),
            ))
            .await;
        let slug = commit_message
            .as_deref()
            .map(sanitize_branch_slug)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("changes-{}", &uuid::Uuid::new_v4().to_string()[..6]));
        let branch_name = format!("feat/{slug}");
        let cwd_c = cwd.clone();
        let br_c = branch_name.clone();
        let created = tokio::task::spawn_blocking(move || {
            saint_git::run_git_with_env(Path::new(&cwd_c), &["checkout", "-b", &br_c], None)
        })
        .await;
        match created {
            Ok(Ok(_)) => {
                branch_result = json!({ "status": "created", "name": branch_name });
            }
            Ok(Err(e)) => {
                let msg = e.to_string();
                let _ = out_tx
                    .send(encode_chunk(
                        &request_id,
                        json!({
                            "actionId": action_id,
                            "cwd": cwd,
                            "action": action,
                            "kind": "action_failed",
                            "phase": "branch",
                            "message": msg,
                        }),
                    ))
                    .await;
                let _ = out_tx
                    .send(encode_exit_err(&request_id, &RpcError::new(msg)))
                    .await;
                return;
            }
            Err(e) => {
                let _ = out_tx
                    .send(encode_exit_err(&request_id, &RpcError::new(e.to_string())))
                    .await;
                return;
            }
        }
    }

    // Phase 2: commit
    if wants_commit {
        let _ = out_tx
            .send(encode_chunk(
                &request_id,
                json!({
                    "actionId": action_id,
                    "cwd": cwd,
                    "action": action,
                    "kind": "phase_started",
                    "phase": "commit",
                    "label": "Committing changes",
                }),
            ))
            .await;
        let cwd_c = cwd.clone();
        let paths_c = file_paths.clone();
        let msg_c = commit_message
            .clone()
            .unwrap_or_else(|| "chore: update workspace".to_string());
        let commit_res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
            let p = Path::new(&cwd_c);
            let st = if feature_branch {
                saint_git::git_status(p).map_err(|e| e.to_string())?
            } else {
                initial
            };
            if st.entries.is_empty() {
                return Ok(json!({ "status": "skipped_no_changes" }));
            }
            saint_git::git_stage_files(p, &paths_c).map_err(|e| e.to_string())?;
            saint_git::git_commit(p, &msg_c).map_err(|e| e.to_string())?;
            let sha = saint_git::git_current_head_sha(p).unwrap_or_else(|| "HEAD".to_string());
            let subject = msg_c.lines().next().unwrap_or("chore: update").to_string();
            Ok(json!({
                "status": "created",
                "commitSha": sha,
                "subject": subject,
            }))
        })
        .await;
        match commit_res {
            Ok(Ok(val)) => commit_result = val,
            Ok(Err(msg)) => {
                let _ = out_tx
                    .send(encode_chunk(
                        &request_id,
                        json!({
                            "actionId": action_id,
                            "cwd": cwd,
                            "action": action,
                            "kind": "action_failed",
                            "phase": "commit",
                            "message": msg,
                        }),
                    ))
                    .await;
                let _ = out_tx
                    .send(encode_exit_err(&request_id, &RpcError::new(msg)))
                    .await;
                return;
            }
            Err(e) => {
                let _ = out_tx
                    .send(encode_exit_err(&request_id, &RpcError::new(e.to_string())))
                    .await;
                return;
            }
        }
    }

    // Phase 3: push
    let mut current_branch_name = String::new();
    if wants_push {
        let _ = out_tx
            .send(encode_chunk(
                &request_id,
                json!({
                    "actionId": action_id,
                    "cwd": cwd,
                    "action": action,
                    "kind": "phase_started",
                    "phase": "push",
                    "label": "Pushing branch",
                }),
            ))
            .await;
        let cwd_c = cwd.clone();
        let env_c = gitlab_env.clone();
        let push_res = tokio::task::spawn_blocking(move || -> Result<(String, Value), String> {
            let p = Path::new(&cwd_c);
            let st = saint_git::git_status(p).map_err(|e| e.to_string())?;
            let br = st.branch.clone().unwrap_or_else(|| "HEAD".to_string());
            let needs_upstream = st.upstream.is_none();
            let out = if needs_upstream {
                saint_git::git_push_with_env(p, Some("origin"), Some(&br), true, Some(&env_c))
            } else {
                saint_git::git_push_with_env(p, None, None, false, Some(&env_c))
            }
            .map_err(|e| e.to_string())?;
            let status_str = if out.to_lowercase().contains("everything up-to-date") {
                "skipped_up_to_date"
            } else {
                "pushed"
            };
            let upstream = st.upstream.unwrap_or_else(|| format!("origin/{br}"));
            Ok((
                br.clone(),
                json!({
                    "status": status_str,
                    "branch": br,
                    "upstreamBranch": upstream,
                    "setUpstream": needs_upstream,
                }),
            ))
        })
        .await;
        match push_res {
            Ok(Ok((br, val))) => {
                current_branch_name = br;
                push_result = val;
            }
            Ok(Err(msg)) => {
                state.gitlab_auth.mark_expired_if_needed(scope_ref, &msg);
                let _ = out_tx
                    .send(encode_chunk(
                        &request_id,
                        json!({
                            "actionId": action_id,
                            "cwd": cwd,
                            "action": action,
                            "kind": "action_failed",
                            "phase": "push",
                            "message": msg,
                        }),
                    ))
                    .await;
                let _ = out_tx
                    .send(encode_exit_err(&request_id, &RpcError::new(msg)))
                    .await;
                return;
            }
            Err(e) => {
                let _ = out_tx
                    .send(encode_exit_err(&request_id, &RpcError::new(e.to_string())))
                    .await;
                return;
            }
        }
    }

    // Phase 4: PR creation / lookup
    if wants_pr {
        let _ = out_tx
            .send(encode_chunk(
                &request_id,
                json!({
                    "actionId": action_id,
                    "cwd": cwd,
                    "action": action,
                    "kind": "phase_started",
                    "phase": "pr",
                    "label": "Creating pull request",
                }),
            ))
            .await;
        if let Ok(existing) = fetch_gh_pr_view(&cwd, None, &gitlab_env).await {
            pr_result = json!({
                "status": "opened_existing",
                "url": existing["url"].as_str().unwrap_or(""),
                "number": existing["number"].as_u64().unwrap_or(1),
                "baseBranch": existing["baseRefName"].as_str().unwrap_or("main"),
                "headBranch": existing["headRefName"].as_str().unwrap_or(&current_branch_name),
                "title": existing["title"].as_str().unwrap_or("Pull Request"),
            });
        } else {
            let title = pr_title_override
                .or_else(|| {
                    commit_message
                        .as_deref()
                        .and_then(|m| m.lines().next())
                        .map(ToString::to_string)
                })
                .unwrap_or_else(|| {
                    if current_branch_name.is_empty() {
                        "Update".to_string()
                    } else {
                        current_branch_name.clone()
                    }
                });
            let body = pr_body_override.unwrap_or_default();
            let mut cmd = no_window_cmd("gh");
            cmd.current_dir(&cwd)
                .args(["pr", "create", "--title", &title, "--body", &body]);
            if pr_draft {
                cmd.arg("--draft");
            }
            for (k, v) in &gitlab_env {
                cmd.env(k, v);
            }
            match tokio::time::timeout(Duration::from_secs(20), cmd.output()).await {
                Ok(Ok(out)) if out.status.success() => {
                    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    let created_view = fetch_gh_pr_view(&cwd, None, &gitlab_env).await.ok();
                    let mut obj = json!({
                        "status": "created",
                        "url": created_view
                            .as_ref()
                            .and_then(|v| v["url"].as_str())
                            .unwrap_or(&url),
                        "title": title,
                    });
                    if let Some(v) = created_view {
                        if let Some(n) = v["number"].as_u64() {
                            obj["number"] = json!(n);
                        }
                        if let Some(b) = v["baseRefName"].as_str() {
                            obj["baseBranch"] = json!(b);
                        }
                        if let Some(h) = v["headRefName"].as_str() {
                            obj["headBranch"] = json!(h);
                        }
                    }
                    pr_result = obj;
                }
                Ok(Ok(out)) => {
                    let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    let err_msg = if msg.is_empty() {
                        "gh pr create failed.".to_string()
                    } else {
                        msg
                    };
                    let _ = out_tx
                        .send(encode_chunk(
                            &request_id,
                            json!({
                                "actionId": action_id,
                                "cwd": cwd,
                                "action": action,
                                "kind": "action_failed",
                                "phase": "pr",
                                "message": err_msg,
                            }),
                        ))
                        .await;
                    let _ = out_tx
                        .send(encode_exit_err(&request_id, &RpcError::new(err_msg)))
                        .await;
                    return;
                }
                Ok(Err(e)) => {
                    let msg = format!("Failed to run gh pr create: {e}");
                    let _ = out_tx
                        .send(encode_exit_err(&request_id, &RpcError::new(msg)))
                        .await;
                    return;
                }
                Err(_) => {
                    let _ = out_tx
                        .send(encode_exit_err(
                            &request_id,
                            &RpcError::new("Timed out creating pull request."),
                        ))
                        .await;
                    return;
                }
            }
        }
    }

    let result = json!({
        "action": action,
        "branch": branch_result,
        "commit": commit_result,
        "push": push_result,
        "pr": pr_result,
    });
    let _ = out_tx
        .send(encode_chunk(
            &request_id,
            json!({
                "actionId": action_id,
                "cwd": cwd,
                "action": action,
                "kind": "action_finished",
                "result": result,
            }),
        ))
        .await;
    let _ = out_tx.send(encode_exit_ok(&request_id, Value::Null)).await;
}

async fn run_create_detached_worktree_stream(
    state: Arc<AppState>,
    payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
    client_scope: Option<String>,
) {
    let scope_ref = client_scope.as_deref();
    let Ok(cwd_str) = req_str(&payload, "cwd") else {
        let _ = out_tx
            .send(encode_exit_err(
                &request_id,
                &RpcError::with_code("Missing required field: cwd", "INVALID_INPUT"),
            ))
            .await;
        return;
    };
    let Ok(ref_str) = req_str(&payload, "ref") else {
        let _ = out_tx
            .send(encode_exit_err(
                &request_id,
                &RpcError::with_code("Missing required field: ref", "INVALID_INPUT"),
            ))
            .await;
        return;
    };
    let cwd = cwd_str.to_string();
    let target_ref = ref_str.to_string();
    let progress_id = payload
        .get("progressId")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let new_branch = payload
        .get("newBranch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let copy_changes_from = payload
        .get("copyChangesFrom")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let start_from_upstream = payload
        .get("startFromUpstream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let wt_path = payload
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            default_worktree_path(
                &state.config.home_dir,
                Path::new(&cwd),
                new_branch.as_deref().unwrap_or(&target_ref),
            )
        });

    let gitlab_env = state.gitlab_auth.child_env_for_scope(scope_ref).await;

    if new_branch.is_some() {
        let _ = out_tx
            .send(encode_chunk(
                &request_id,
                json!({
                    "progressId": progress_id,
                    "kind": "phase_started",
                    "phase": "branch",
                }),
            ))
            .await;
    }

    let _ = out_tx
        .send(encode_chunk(
            &request_id,
            json!({
                "progressId": progress_id,
                "kind": "phase_started",
                "phase": "worktree",
            }),
        ))
        .await;

    let cwd_c = cwd.clone();
    let wt_c = wt_path.clone();
    let ref_c = target_ref.clone();
    let nb_c = new_branch.clone();
    let env_c = gitlab_env.clone();
    let copy_src_c = copy_changes_from.clone();
    let create_res = tokio::task::spawn_blocking(move || {
        create_detached_worktree_sync(
            Path::new(&cwd_c),
            &wt_c,
            &ref_c,
            nb_c.as_deref(),
            copy_src_c.as_deref(),
            start_from_upstream,
            &env_c,
        )
    })
    .await;

    let resolved_ref = match create_res {
        Ok(Ok(r)) => r,
        Ok(Err(msg)) => {
            state.gitlab_auth.mark_expired_if_needed(scope_ref, &msg);
            let _ = out_tx
                .send(encode_exit_err(&request_id, &RpcError::new(msg)))
                .await;
            return;
        }
        Err(e) => {
            let _ = out_tx
                .send(encode_exit_err(&request_id, &RpcError::new(e.to_string())))
                .await;
            return;
        }
    };

    if let Some(src_dir) = copy_changes_from {
        let _ = out_tx
            .send(encode_chunk(
                &request_id,
                json!({
                    "progressId": progress_id,
                    "kind": "phase_started",
                    "phase": "copy-changes",
                }),
            ))
            .await;
        let wt_c = wt_path.clone();
        let _ = tokio::task::spawn_blocking(move || {
            copy_working_tree_changes(Path::new(&src_dir), Path::new(&wt_c));
        })
        .await;
    }

    if let Some(scope) = crate::client_access::ownership_scope(&state, scope_ref) {
        // Git runs on the fresh worktree before a thread records it; until then only its
        // creating client may use it.
        crate::client_access::reserve_worktree(&wt_path, &scope);
    }
    let _ = out_tx
        .send(encode_chunk(
            &request_id,
            json!({
                "progressId": progress_id,
                "kind": "completed",
                "result": {
                    "worktree": {
                        "path": wt_path,
                        "ref": resolved_ref,
                        "branch": new_branch,
                    }
                }
            }),
        ))
        .await;
    let _ = out_tx.send(encode_exit_ok(&request_id, Value::Null)).await;
}

async fn run_provision_github_stream(
    state: Arc<AppState>,
    payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
    client_scope: Option<String>,
) {
    let scope_ref = client_scope.as_deref();
    let operation_id = payload
        .get("operationId")
        .and_then(Value::as_str)
        .unwrap_or("provision")
        .to_string();
    let Ok(repository) = req_str(&payload, "repository").map(ToString::to_string) else {
        let _ = out_tx
            .send(encode_exit_err(
                &request_id,
                &RpcError::with_code("Missing required field: repository", "INVALID_INPUT"),
            ))
            .await;
        return;
    };
    let Ok(dest_parent) = req_str(&payload, "destinationParent").map(ToString::to_string) else {
        let _ = out_tx
            .send(encode_exit_err(
                &request_id,
                &RpcError::with_code("Missing required field: destinationParent", "INVALID_INPUT"),
            ))
            .await;
        return;
    };
    let Ok(dir_name) = req_str(&payload, "directoryName").map(ToString::to_string) else {
        let _ = out_tx
            .send(encode_exit_err(
                &request_id,
                &RpcError::with_code("Missing required field: directoryName", "INVALID_INPUT"),
            ))
            .await;
        return;
    };
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("project-{}", uuid::Uuid::new_v4()));
    let new_project_space_id = payload
        .get("newProjectSpaceId")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let default_model_selection = payload
        .get("defaultModelSelection")
        .cloned()
        .unwrap_or_else(|| json!({ "provider": "claudeAgent", "model": "claude-sonnet-4-6" }));
    let created_at = payload
        .get("createdAt")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true));

    let send_phase = |phase: &str, msg: &str| {
        encode_chunk(
            &request_id,
            json!({
                "operationId": operation_id,
                "kind": "phase",
                "phase": phase,
                "message": msg,
            }),
        )
    };

    let _ = out_tx
        .send(send_phase(
            "validating",
            "Validating repository and destination",
        ))
        .await;
    if dir_name.contains('/') || dir_name.contains('\\') || dir_name == ".." || dir_name == "." {
        let _ = out_tx
            .send(encode_exit_err(
                &request_id,
                &RpcError::with_code("Invalid directoryName.", "INVALID_INPUT"),
            ))
            .await;
        return;
    }

    let parent_path = PathBuf::from(&dest_parent);
    if !parent_path.exists() {
        if let Err(err) = std::fs::create_dir_all(&parent_path) {
            let _ = out_tx
                .send(encode_exit_err(
                    &request_id,
                    &RpcError::new(format!("Failed to create destination folder: {err}")),
                ))
                .await;
            return;
        }
    }
    let workspace_path = parent_path.join(&dir_name);
    let workspace_root = workspace_path.to_string_lossy().to_string();

    let _ = out_tx
        .send(send_phase(
            "resolving-access",
            "Resolving repository access",
        ))
        .await;
    let gitlab_env = state.gitlab_auth.child_env_for_scope(scope_ref).await;

    let checkout_mode = if workspace_path.join(".git").exists() {
        "reused"
    } else {
        if workspace_path.exists() {
            let is_empty = std::fs::read_dir(&workspace_path)
                .map(|mut rd| rd.next().is_none())
                .unwrap_or(false);
            if !is_empty {
                let _ = out_tx
                    .send(encode_exit_err(
                        &request_id,
                        &RpcError::with_code(
                            format!(
                                "Destination already exists and is not empty: {workspace_root}"
                            ),
                            "CONFLICT",
                        ),
                    ))
                    .await;
                return;
            }
        }
        let _ = out_tx
            .send(send_phase("cloning", &format!("Cloning {repository}")))
            .await;
        let _ = out_tx
            .send(encode_chunk(
                &request_id,
                json!({
                    "operationId": operation_id,
                    "kind": "clone-progress",
                    "phase": "cloning",
                    "message": format!("Cloning into {workspace_root}..."),
                }),
            ))
            .await;

        let clone_url = if repository.starts_with("http://")
            || repository.starts_with("https://")
            || repository.starts_with("git@")
            || repository.starts_with("ssh://")
        {
            repository.clone()
        } else {
            format!("https://github.com/{}.git", repository.trim_matches('/'))
        };

        let mut cloned = false;
        let mut last_err = String::new();
        // Prefer `gh repo clone` for owner/repo slugs when `gh` is available.
        if !repository.contains("://") && !repository.starts_with("git@") {
            let mut gh_cmd = no_window_cmd("gh");
            gh_cmd.args(["repo", "clone", &repository, &workspace_root]);
            for (k, v) in &gitlab_env {
                gh_cmd.env(k, v);
            }
            if let Ok(Ok(out)) =
                tokio::time::timeout(Duration::from_secs(180), gh_cmd.output()).await
            {
                if out.status.success() {
                    cloned = true;
                } else {
                    last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                }
            }
        }
        if !cloned {
            let mut git_cmd = no_window_cmd("git");
            git_cmd.args(["clone", &clone_url, &workspace_root]);
            for (k, v) in &gitlab_env {
                git_cmd.env(k, v);
            }
            match tokio::time::timeout(Duration::from_secs(180), git_cmd.output()).await {
                Ok(Ok(out)) if out.status.success() => {}
                Ok(Ok(out)) => {
                    let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    let err_str = if !msg.is_empty() {
                        msg
                    } else if !last_err.is_empty() {
                        last_err
                    } else {
                        "git clone failed.".to_string()
                    };
                    state
                        .gitlab_auth
                        .mark_expired_if_needed(scope_ref, &err_str);
                    let _ = out_tx
                        .send(encode_exit_err(&request_id, &RpcError::new(err_str)))
                        .await;
                    return;
                }
                Ok(Err(e)) => {
                    let _ = out_tx
                        .send(encode_exit_err(
                            &request_id,
                            &RpcError::new(format!("Failed to execute git clone: {e}")),
                        ))
                        .await;
                    return;
                }
                Err(_) => {
                    let _ = out_tx
                        .send(encode_exit_err(
                            &request_id,
                            &RpcError::new("Repository clone timed out."),
                        ))
                        .await;
                    return;
                }
            }
        }
        "created"
    };

    let _ = out_tx
        .send(send_phase("verifying", "Verifying repository checkout"))
        .await;
    if !saint_git::git_is_repo(&workspace_path) {
        let _ = out_tx
            .send(encode_exit_err(
                &request_id,
                &RpcError::new("Cloned folder is not a valid git repository."),
            ))
            .await;
        return;
    }

    let _ = out_tx
        .send(send_phase("registering", "Registering project"))
        .await;
    let mut final_project_id = project_id.clone();
    let existing_id = state.db.as_ref().and_then(|db_mutex| {
        let db = db_mutex.lock().ok()?;
        db.find_project_by_workspace_root(&workspace_root)
            .ok()
            .flatten()
    });
    if let Some(existing) = existing_id {
        final_project_id = existing;
    } else {
        let _ = crate::rpc::orchestration::dispatch_command(
            state.clone(),
            json!({
                "type": "project.create",
                "projectId": final_project_id,
                "kind": "project",
                "title": dir_name,
                "workspaceRoot": workspace_root,
                "defaultModelSelection": default_model_selection,
                "spaceId": new_project_space_id,
                "createdAt": created_at,
            }),
        )
        .await;
    }

    let _ = out_tx
        .send(encode_chunk(
            &request_id,
            json!({
                "operationId": operation_id,
                "kind": "completed",
                "result": {
                    "operationId": operation_id,
                    "repository": repository,
                    "workspaceRoot": workspace_root,
                    "projectId": final_project_id,
                    "checkout": checkout_mode,
                }
            }),
        ))
        .await;
    let _ = out_tx.send(encode_exit_ok(&request_id, Value::Null)).await;
}

// ---------------------------------------------------------------------------
// GitHub Inbox & Pull Requests RPC implementations
// ---------------------------------------------------------------------------

/// TypeScript `GitManager.resolvePullRequest`: the pull request `reference` names, read with
/// the GitHub CLI in `cwd`.
pub(crate) async fn resolve_pull_request(
    state: &AppState,
    cwd: &str,
    reference: &str,
    scope: Option<&str>,
) -> Result<Value, RpcError> {
    let gitlab_env = state.gitlab_auth.child_env_for_scope(scope).await;
    let raw = fetch_gh_pr_view(cwd, Some(reference), &gitlab_env)
        .await
        .map_err(|err| RpcError::exception("Error", err.message))?;
    Ok(map_gh_resolved_pr(&raw))
}

/// TypeScript `GitManager.pullRequestForBranch` for the branch `cwd` is on: null when it has
/// none, `None` when GitHub could not be asked.
pub(crate) async fn pull_request_of_checkout(state: &AppState, cwd: &Path) -> Option<Value> {
    let gitlab_env = state.gitlab_auth.child_env_for_scope(None).await;
    match fetch_gh_pr_view(&cwd.to_string_lossy(), None, &gitlab_env).await {
        Ok(raw) => Some(map_gh_resolved_pr(&raw)),
        Err(error) if error.message.starts_with("no pull requests found") => Some(Value::Null),
        Err(error) => {
            tracing::debug!(error = %error.message, "pull request lookup unavailable");
            None
        }
    }
}

async fn fetch_gh_pr_view(
    cwd: &str,
    reference: Option<&str>,
    extra_env: &HashMap<String, String>,
) -> Result<Value, RpcError> {
    if !Path::new(cwd).is_dir() {
        return Err(RpcError::exception("Error", format!(
            "GitHub CLI failed in execute: GitHub CLI command failed: Working directory not found: {cwd}"
        )));
    }
    let mut args = vec![
        "pr".to_string(),
        "view".to_string(),
        "--json".to_string(),
        "number,title,url,baseRefName,headRefName,state,isDraft,mergeable,additions,deletions,changedFiles,statusCheckRollup".to_string(),
    ];
    if let Some(r) = reference.filter(|s| !s.is_empty()) {
        args.insert(2, r.to_string());
    }
    let mut cmd = no_window_cmd("gh");
    cmd.args(&args).current_dir(cwd);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = tokio::time::timeout(Duration::from_secs(12), cmd.output())
        .await
        .map_err(|_| RpcError::new("Timed out querying GitHub pull request."))?
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                pull_requests_unavailable_error(
                    "gh-not-installed",
                    "GitHub CLI (`gh`) is not installed on this host.",
                )
            } else {
                RpcError::new(format!("Failed to execute gh CLI: {e}"))
            }
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            RpcError::new("No pull request found for current branch.")
        } else {
            classify_gh_failure(&stderr)
        });
    }
    serde_json::from_slice::<Value>(&out.stdout)
        .map_err(|e| RpcError::new(format!("Invalid gh pr view JSON: {e}")))
}

fn map_gh_resolved_pr(raw: &Value) -> Value {
    let state_str = match raw["state"].as_str().unwrap_or("OPEN") {
        "MERGED" => "merged",
        "CLOSED" => "closed",
        _ => "open",
    };
    let mergeability = match raw["mergeable"].as_str().unwrap_or("UNKNOWN") {
        "MERGEABLE" => "mergeable",
        "CONFLICTING" => "conflicting",
        _ => "unknown",
    };
    json!({
        "number": raw["number"].as_u64().unwrap_or(1).max(1),
        "title": raw["title"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or("Pull Request"),
        "url": raw["url"].as_str().unwrap_or(""),
        "baseBranch": raw["baseRefName"].as_str().filter(|s| !s.is_empty()).unwrap_or("main"),
        "headBranch": raw["headRefName"].as_str().filter(|s| !s.is_empty()).unwrap_or("HEAD"),
        "state": state_str,
        "isDraft": raw["isDraft"].as_bool().unwrap_or(false),
        "mergeability": mergeability,
        "additions": raw["additions"].as_u64(),
        "deletions": raw["deletions"].as_u64(),
        "changedFiles": raw["changedFiles"].as_u64(),
    })
}

fn map_gh_actor(raw: &Value) -> Value {
    let Some(obj) = raw.as_object() else {
        return Value::Null;
    };
    let Some(login) = obj
        .get("login")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Value::Null;
    };
    json!({
        "login": login,
        "name": obj.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()),
        "avatarUrl": obj.get("avatarUrl").or_else(|| obj.get("avatar_url")).and_then(Value::as_str),
        "url": obj.get("url").or_else(|| obj.get("html_url")).and_then(Value::as_str),
    })
}

fn map_gh_labels(raw: &Value) -> Vec<Value> {
    raw.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|l| {
                    let name = l["name"].as_str()?.trim();
                    if name.is_empty() {
                        return None;
                    }
                    Some(json!({
                        "name": name,
                        "color": l["color"].as_str(),
                    }))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn map_gh_actors(raw: &Value) -> Vec<Value> {
    raw.as_array()
        .map(|arr| {
            arr.iter()
                .map(map_gh_actor)
                .filter(|v| !v.is_null())
                .collect()
        })
        .unwrap_or_default()
}

fn map_check_status(raw: &str) -> &'static str {
    match raw.to_ascii_uppercase().as_str() {
        "SUCCESS" => "success",
        "FAILURE" | "ERROR" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE" => "failure",
        "SKIPPED" => "skipped",
        "NEUTRAL" | "STALE" => "neutral",
        "CANCELLED" => "cancelled",
        _ => "pending",
    }
}

fn resolve_project_context(state: &AppState, project_id: &str) -> (String, String) {
    if let Some(db_mutex) = &state.db {
        if let Ok(db) = db_mutex.lock() {
            if let Ok(Some(proj)) = db.get_project_json(project_id) {
                let title = proj["title"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(project_id)
                    .to_string();
                let root = proj["workspaceRoot"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| state.config.cwd.to_string_lossy().to_string());
                return (title, root);
            }
        }
    }
    (
        project_id.to_string(),
        state.config.cwd.to_string_lossy().to_string(),
    )
}

async fn handle_github_inbox_list(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let wanted_state = payload
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("open");
    let gh_state = if wanted_state == "closed" {
        "closed"
    } else {
        "open"
    };

    let viewer_login = tokio::time::timeout(
        Duration::from_secs(4),
        no_window_cmd("gh")
            .args(["api", "user", "--jq", ".login"])
            .output(),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .filter(|out| out.status.success())
    .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
    .filter(|login| !login.is_empty());

    type InboxProjectList = Vec<(String, String, String)>;
    type InboxPinSet = HashSet<(String, String, i64)>;
    let (projects, pins): (InboxProjectList, InboxPinSet) = {
        let mut projs = Vec::new();
        let mut pin_set = HashSet::new();
        if let Some(db_mutex) = &state.db {
            if let Ok(db) = db_mutex.lock() {
                if let Ok(list) = db.list_projects_json() {
                    for p in list {
                        if let (Some(id), Some(title), Some(root)) = (
                            p["id"].as_str(),
                            p["title"].as_str(),
                            p["workspaceRoot"].as_str(),
                        ) {
                            if !id.is_empty() && !title.is_empty() && !root.is_empty() {
                                projs.push((id.to_string(), title.to_string(), root.to_string()));
                            }
                        }
                    }
                }
                if let Ok(ps) = db.list_pull_request_pins() {
                    pin_set = ps;
                }
            }
        }
        (projs, pin_set)
    };

    // Group projects by their GitHub `owner/repo` slug.
    let mut repo_projects: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for (id, title, root) in projects {
        if let Some(parsed) = github_origin(&root).await {
            if let Some(slug) = parsed["nameWithOwner"].as_str() {
                repo_projects
                    .entry(slug.to_string())
                    .or_default()
                    .push((id, title));
            }
        }
    }

    let mut items: Vec<Value> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut batches: Vec<Value> = Vec::new();
    let mut review_requested_count: usize = 0;
    let now_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

    if viewer_login.is_some() {
        for (repo, projs) in repo_projects {
            let Some((primary_id, primary_title)) = projs.first().cloned() else {
                continue;
            };
            let repo_key = repo.to_ascii_lowercase();
            let pr_out = tokio::time::timeout(
                Duration::from_secs(10),
                no_window_cmd("gh")
                    .args([
                        "pr",
                        "list",
                        "--repo",
                        &repo,
                        "--state",
                        gh_state,
                        "--limit",
                        "30",
                        "--json",
                        "number,title,url,author,headRefName,baseRefName,state,isDraft,additions,deletions,createdAt,updatedAt,reviewDecision,reviewRequests,labels,assignees,comments,mergeable",
                    ])
                    .output(),
            )
            .await;

            match pr_out {
                Ok(Ok(o)) if o.status.success() => {
                    let prs: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap_or_default();
                    for pr in prs {
                        let number = pr["number"].as_i64().unwrap_or(0);
                        let title = pr["title"].as_str().unwrap_or("").trim();
                        let url = pr["url"].as_str().unwrap_or("").trim();
                        if number <= 0 || title.is_empty() || url.is_empty() {
                            continue;
                        }
                        let author = map_gh_actor(&pr["author"]);
                        let assignees = map_gh_actors(&pr["assignees"]);
                        let authored = viewer_login
                            .as_deref()
                            .is_some_and(|v| author["login"].as_str() == Some(v));
                        let assigned = viewer_login.as_deref().is_some_and(|v| {
                            assignees.iter().any(|a| a["login"].as_str() == Some(v))
                        });
                        let review_requested = viewer_login.as_deref().is_some_and(|v| {
                            pr["reviewRequests"]
                                .as_array()
                                .is_some_and(|rr| rr.iter().any(|r| r["login"].as_str() == Some(v)))
                        });
                        if gh_state == "open" && review_requested {
                            review_requested_count += 1;
                        }
                        let pr_state = match pr["state"].as_str().unwrap_or("OPEN") {
                            "MERGED" => "merged",
                            "CLOSED" => "closed",
                            _ => "open",
                        };
                        let mergeability = match pr["mergeable"].as_str().unwrap_or("UNKNOWN") {
                            "MERGEABLE" => "mergeable",
                            "CONFLICTING" => "conflicting",
                            _ => "unknown",
                        };
                        let contexts: Vec<Value> = projs
                            .iter()
                            .map(|(pid, ptitle)| {
                                json!({
                                    "projectId": pid,
                                    "projectTitle": ptitle,
                                    "isPinned": pins.contains(&(pid.clone(), repo_key.clone(), number)),
                                })
                            })
                            .collect();
                        let is_pinned =
                            pins.contains(&(primary_id.clone(), repo_key.clone(), number));
                        items.push(json!({
                            "kind": "pullRequest",
                            "projectId": primary_id,
                            "projectTitle": primary_title,
                            "projectContexts": contexts,
                            "repository": repo,
                            "number": number,
                            "title": title,
                            "url": url,
                            "author": author,
                            "headBranch": pr["headRefName"].as_str().filter(|s| !s.is_empty()).unwrap_or("HEAD"),
                            "baseBranch": pr["baseRefName"].as_str().filter(|s| !s.is_empty()).unwrap_or("main"),
                            "state": pr_state,
                            "isDraft": pr["isDraft"].as_bool().unwrap_or(false),
                            "additions": pr["additions"].as_u64().unwrap_or(0),
                            "deletions": pr["deletions"].as_u64().unwrap_or(0),
                            "createdAt": pr["createdAt"].as_str().unwrap_or(&now_iso),
                            "updatedAt": pr["updatedAt"].as_str().unwrap_or(&now_iso),
                            "reviewDecision": pr["reviewDecision"].as_str().filter(|s| !s.is_empty()),
                            "viewerReviewRequested": review_requested,
                            "isPinned": is_pinned,
                            "mergeability": mergeability,
                            "stack": Value::Null,
                            "labels": map_gh_labels(&pr["labels"]),
                            "commentCount": pr["comments"].as_array().map(|a| a.len()).unwrap_or(0),
                            "assignees": assignees,
                            "viewerInvolvement": {
                                "authored": authored,
                                "assigned": assigned,
                                "involved": authored || assigned || review_requested,
                            }
                        }));
                    }
                }
                Ok(Ok(o)) => {
                    let msg = String::from_utf8_lossy(&o.stderr).trim().to_string();
                    errors.push(json!({
                        "projectId": primary_id,
                        "projectTitle": primary_title,
                        "repository": repo,
                        "message": if msg.is_empty() { "Failed to query pull requests".to_string() } else { msg },
                        "reason": "unavailable",
                        "retryAt": Value::Null,
                        "showingCachedData": false,
                    }));
                }
                _ => {}
            }

            let issue_out = tokio::time::timeout(
                Duration::from_secs(10),
                no_window_cmd("gh")
                    .args([
                        "issue",
                        "list",
                        "--repo",
                        &repo,
                        "--state",
                        gh_state,
                        "--limit",
                        "30",
                        "--json",
                        "number,title,url,author,state,stateReason,labels,assignees,comments,createdAt,updatedAt,closedAt",
                    ])
                    .output(),
            )
            .await;

            if let Ok(Ok(o)) = issue_out {
                if o.status.success() {
                    let issues: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap_or_default();
                    for issue in issues {
                        let number = issue["number"].as_i64().unwrap_or(0);
                        let title = issue["title"].as_str().unwrap_or("").trim();
                        let url = issue["url"].as_str().unwrap_or("").trim();
                        if number <= 0 || title.is_empty() || url.is_empty() {
                            continue;
                        }
                        let author = map_gh_actor(&issue["author"]);
                        let assignees = map_gh_actors(&issue["assignees"]);
                        let authored = viewer_login
                            .as_deref()
                            .is_some_and(|v| author["login"].as_str() == Some(v));
                        let assigned = viewer_login.as_deref().is_some_and(|v| {
                            assignees.iter().any(|a| a["login"].as_str() == Some(v))
                        });
                        let st_str = match issue["state"].as_str().unwrap_or("OPEN") {
                            "CLOSED" => "closed",
                            _ => "open",
                        };
                        let state_reason = match issue["stateReason"].as_str() {
                            Some("COMPLETED") => Value::String("completed".to_string()),
                            Some("NOT_PLANNED") => Value::String("not-planned".to_string()),
                            Some("DUPLICATE") => Value::String("duplicate".to_string()),
                            _ => Value::Null,
                        };
                        let contexts: Vec<Value> = projs
                            .iter()
                            .map(|(pid, ptitle)| {
                                json!({
                                    "projectId": pid,
                                    "projectTitle": ptitle,
                                    "isPinned": pins.contains(&(pid.clone(), repo_key.clone(), number)),
                                })
                            })
                            .collect();
                        let is_pinned =
                            pins.contains(&(primary_id.clone(), repo_key.clone(), number));
                        items.push(json!({
                            "kind": "issue",
                            "projectId": primary_id,
                            "projectTitle": primary_title,
                            "projectContexts": contexts,
                            "repository": repo,
                            "number": number,
                            "title": title,
                            "url": url,
                            "author": author,
                            "state": st_str,
                            "stateReason": state_reason,
                            "labels": map_gh_labels(&issue["labels"]),
                            "assignees": assignees,
                            "commentCount": issue["comments"].as_array().map(|a| a.len()).unwrap_or(0),
                            "createdAt": issue["createdAt"].as_str().unwrap_or(&now_iso),
                            "updatedAt": issue["updatedAt"].as_str().unwrap_or(&now_iso),
                            "closedAt": issue["closedAt"].as_str().filter(|s| !s.is_empty()),
                            "isPinned": is_pinned,
                            "viewerInvolvement": {
                                "authored": authored,
                                "assigned": assigned,
                                "involved": authored || assigned,
                            }
                        }));
                    }
                }
            }

            batches.push(json!({
                "repository": repo,
                "projectIds": projs.iter().map(|(id, _)| id).collect::<Vec<_>>(),
                "truncatedPullRequests": false,
                "truncatedIssues": false,
                "fetchedAt": now_iso,
            }));
        }
    }

    Ok(json!({
        "viewer": viewer_login.map(Value::String).unwrap_or(Value::Null),
        "items": items,
        "errors": errors,
        "repositoryBatches": batches,
        "rateLimit": Value::Null,
        "reviewRequestedCount": review_requested_count,
        "reviewRequestedCountIncomplete": !errors.is_empty(),
    }))
}

/// The inbox as the requesting client may see it: unchanged on an unscoped server, scoped to
/// the client's own projects on a client-scoped one.
fn github_inbox_for_client(state: &AppState, scope_ref: Option<&str>, result: Value) -> Value {
    match crate::client_access::ownership_scope(state, scope_ref) {
        None => result,
        Some(scope) => {
            let model = crate::client_access::ClientReadModel::load(state);
            scope_github_inbox_to_client(result, &model, &scope)
        }
    }
}

/// On a client-scoped server, keeps only the inbox items, errors and repository batches of
/// projects the client owns (TS wsRpc.ts `githubInboxList`). Batches left with no owned
/// project are dropped; every other field passes through unchanged.
fn scope_github_inbox_to_client(
    mut result: Value,
    model: &crate::client_access::ClientReadModel,
    scope: &str,
) -> Value {
    let owns_id = |id: &Value| id.as_str().is_some_and(|id| model.owns_project(scope, id));
    for key in ["items", "errors"] {
        if let Some(list) = result.get_mut(key).and_then(Value::as_array_mut) {
            list.retain(|entry| entry.get("projectId").is_some_and(owns_id));
        }
    }
    if let Some(batches) = result
        .get_mut("repositoryBatches")
        .and_then(Value::as_array_mut)
    {
        batches.retain_mut(|batch| {
            let Some(ids) = batch.get_mut("projectIds").and_then(Value::as_array_mut) else {
                return false;
            };
            ids.retain(owns_id);
            !ids.is_empty()
        });
    }
    result
}

async fn handle_github_issue_detail(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let project_id = req_str(payload, "projectId")?;
    let repository = req_str(payload, "repository")?;
    let number = payload
        .get("number")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .ok_or_else(|| RpcError::with_code("Missing required field: number", "INVALID_INPUT"))?;
    let (project_title, workspace_root) = resolve_project_context(state, project_id);

    let out = tokio::time::timeout(
        Duration::from_secs(12),
        no_window_cmd("gh")
            .args([
                "issue",
                "view",
                &number.to_string(),
                "--repo",
                repository,
                "--json",
                "number,title,url,author,state,stateReason,labels,assignees,body,comments,createdAt,updatedAt,closedAt",
            ])
            .output(),
    )
    .await
    .map_err(|_| RpcError::new("Timed out querying GitHub issue."))?
    .map_err(|e| RpcError::new(format!("Failed to execute gh CLI: {e}")))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(RpcError::new(if stderr.is_empty() {
            "Failed to fetch GitHub issue detail.".to_string()
        } else {
            stderr
        }));
    }
    let raw: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| RpcError::new(format!("Invalid gh issue JSON: {e}")))?;
    let now_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let comments: Vec<Value> = raw["comments"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .enumerate()
                .map(|(idx, c)| {
                    json!({
                        "id": c["id"].as_str().filter(|s| !s.is_empty()).map(ToString::to_string).unwrap_or_else(|| format!("issue-comment-{idx}")),
                        "kind": "issue-comment",
                        "author": map_gh_actor(&c["author"]),
                        "body": c["body"].as_str().unwrap_or(""),
                        "createdAt": c["createdAt"].as_str().unwrap_or(&now_iso),
                        "updatedAt": c["updatedAt"].as_str().filter(|s| !s.is_empty()),
                        "url": c["url"].as_str(),
                        "path": Value::Null,
                        "reviewState": Value::Null,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let state_reason = match raw["stateReason"].as_str() {
        Some("COMPLETED") => Value::String("completed".to_string()),
        Some("NOT_PLANNED") => Value::String("not-planned".to_string()),
        Some("DUPLICATE") => Value::String("duplicate".to_string()),
        _ => Value::Null,
    };

    Ok(json!({
        "projectId": project_id,
        "projectTitle": project_title,
        "workspaceRoot": workspace_root,
        "repository": repository,
        "number": number,
        "title": raw["title"].as_str().filter(|s| !s.is_empty()).unwrap_or("Issue"),
        "url": raw["url"].as_str().unwrap_or(""),
        "author": map_gh_actor(&raw["author"]),
        "state": if raw["state"].as_str() == Some("CLOSED") { "closed" } else { "open" },
        "stateReason": state_reason,
        "labels": map_gh_labels(&raw["labels"]),
        "assignees": map_gh_actors(&raw["assignees"]),
        "commentCount": comments.len(),
        "createdAt": raw["createdAt"].as_str().unwrap_or(&now_iso),
        "updatedAt": raw["updatedAt"].as_str().unwrap_or(&now_iso),
        "closedAt": raw["closedAt"].as_str().filter(|s| !s.is_empty()),
        "body": raw["body"].as_str().unwrap_or(""),
        "comments": comments,
        "commentsTruncated": false,
    }))
}

async fn handle_github_issue_comment(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let project_id = req_str(payload, "projectId")?;
    let repository = req_str(payload, "repository")?;
    let body = req_str(payload, "body")?;
    let number = payload
        .get("number")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .ok_or_else(|| RpcError::with_code("Missing required field: number", "INVALID_INPUT"))?;
    let (_, workspace_root) = resolve_project_context(state, project_id);

    let out = tokio::time::timeout(
        Duration::from_secs(15),
        no_window_cmd("gh")
            .args([
                "issue",
                "comment",
                &number.to_string(),
                "--repo",
                repository,
                "--body",
                body,
            ])
            .output(),
    )
    .await
    .map_err(|_| RpcError::new("Timed out posting GitHub issue comment."))?
    .map_err(|e| RpcError::new(format!("Failed to execute gh CLI: {e}")))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(RpcError::new(if stderr.is_empty() {
            "Failed to post issue comment.".to_string()
        } else {
            stderr
        }));
    }
    Ok(json!({
        "projectId": project_id,
        "repository": repository,
        "number": number,
        "workspaceRoot": workspace_root,
    }))
}

async fn project_repository(
    state: &AppState,
    payload: &Value,
    require_remote: bool,
) -> Result<String, RpcError> {
    let project_id = req_str(payload, "projectId")?;
    let repository = req_str(payload, "repository")?.trim();
    if !crate::pr_auto_fix::is_valid_github_repo_name_with_owner(repository) {
        return Err(RpcError::new("Invalid GitHub repository identity."));
    }
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Saint database unavailable."))?;
    let project = db
        .lock()
        .map_err(|_| RpcError::new("Saint database unavailable."))?
        .get_project_json(project_id)
        .map_err(|e| RpcError::new(e.to_string()))?
        .filter(|p| p["kind"] == "project")
        .ok_or_else(|| RpcError::new("Project not found."))?;
    // Clearing a pin remains possible after its remote was removed.
    let repository = if require_remote {
        let cwd = req_str(&project, "workspaceRoot")?;
        let output = tokio::time::timeout(
            Duration::from_secs(3),
            no_window_cmd("git")
                .args(["-C", cwd, "remote", "-v"])
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .filter(|out| out.status.success())
        .ok_or_else(|| RpcError::new("GitHub repository inventory is unavailable."))?;
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| parse_github_remote(line.split_whitespace().nth(1)?))
            .find_map(|remote| {
                remote["nameWithOwner"]
                    .as_str()
                    .filter(|slug| slug.eq_ignore_ascii_case(repository))
                    .map(str::to_string)
            })
            .ok_or_else(|| {
                RpcError::exception("Error", "GitHub repository does not belong to the selected project.")
            })?
    } else {
        repository.to_string()
    };
    Ok(repository)
}

async fn handle_pull_request_detail(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let project_id = req_str(payload, "projectId")?;
    let repository = &project_repository(state, payload, true).await?;
    let number = payload
        .get("number")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .ok_or_else(|| RpcError::with_code("Missing required field: number", "INVALID_INPUT"))?;
    let (project_title, workspace_root) = resolve_project_context(state, project_id);

    let out = tokio::time::timeout(
        Duration::from_secs(15),
        no_window_cmd("gh")
            .args([
                "pr",
                "view",
                &number.to_string(),
                "--repo",
                repository,
                "--json",
                "number,title,body,url,author,state,isDraft,mergeable,mergeStateStatus,reviewDecision,additions,deletions,changedFiles,headRefName,baseRefName,createdAt,updatedAt,mergedAt,closedAt,maintainerCanModify,reviewRequests,labels,statusCheckRollup,comments,reviews,commits",
            ])
            .output(),
    )
    .await
    .map_err(|_| RpcError::new("Timed out querying pull request detail."))?
    .map_err(|e| RpcError::new(format!("Failed to execute gh CLI: {e}")))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(RpcError::new(if stderr.is_empty() {
            "Failed to fetch pull request detail.".to_string()
        } else {
            stderr
        }));
    }
    let raw: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| RpcError::new(format!("Invalid gh pr detail JSON: {e}")))?;
    let now_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

    let pr_state = match raw["state"].as_str().unwrap_or("OPEN") {
        "MERGED" => "merged",
        "CLOSED" => "closed",
        _ => "open",
    };
    let mergeability = match raw["mergeable"].as_str().unwrap_or("UNKNOWN") {
        "MERGEABLE" => "mergeable",
        "CONFLICTING" => "conflicting",
        _ => "unknown",
    };
    let checks: Vec<Value> = raw["statusCheckRollup"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|c| {
                    let conclusion = c["conclusion"]
                        .as_str()
                        .or_else(|| c["state"].as_str())
                        .unwrap_or("PENDING");
                    json!({
                        "name": c["name"].as_str().or_else(|| c["context"].as_str()).filter(|s| !s.is_empty()).unwrap_or("check"),
                        "status": map_check_status(conclusion),
                        "description": c["description"].as_str(),
                        "url": c["detailsUrl"].as_str().or_else(|| c["targetUrl"].as_str()),
                        "startedAt": c["startedAt"].as_str().filter(|s| !s.is_empty()),
                        "completedAt": c["completedAt"].as_str().filter(|s| !s.is_empty()),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let mut comments: Vec<Value> = Vec::new();
    if let Some(arr) = raw["comments"].as_array() {
        for (idx, c) in arr.iter().enumerate() {
            comments.push(json!({
                "id": c["id"].as_str().filter(|s| !s.is_empty()).map(ToString::to_string).unwrap_or_else(|| format!("comment-{idx}")),
                "kind": "issue-comment",
                "author": map_gh_actor(&c["author"]),
                "body": c["body"].as_str().unwrap_or(""),
                "createdAt": c["createdAt"].as_str().unwrap_or(&now_iso),
                "updatedAt": c["updatedAt"].as_str().filter(|s| !s.is_empty()),
                "url": c["url"].as_str(),
                "path": Value::Null,
                "reviewState": Value::Null,
            }));
        }
    }
    if let Some(arr) = raw["reviews"].as_array() {
        for (idx, r) in arr.iter().enumerate() {
            let body = r["body"].as_str().unwrap_or("");
            let rev_state = r["state"].as_str();
            if body.is_empty() && rev_state.is_none() {
                continue;
            }
            comments.push(json!({
                "id": r["id"].as_str().filter(|s| !s.is_empty()).map(ToString::to_string).unwrap_or_else(|| format!("review-{idx}")),
                "kind": "review",
                "author": map_gh_actor(&r["author"]),
                "body": body,
                "createdAt": r["submittedAt"].as_str().unwrap_or(&now_iso),
                "updatedAt": Value::Null,
                "url": r["url"].as_str(),
                "path": Value::Null,
                "reviewState": rev_state,
            }));
        }
    }

    let commits: Vec<Value> = raw["commits"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let oid = c["oid"].as_str()?.trim();
                    if oid.is_empty() {
                        return None;
                    }
                    let authors: Vec<Value> = c["authors"]
                        .as_array()
                        .map(|aa| {
                            aa.iter()
                                .map(|a| {
                                    json!({
                                        "login": a["login"].as_str().filter(|s| !s.is_empty()),
                                        "name": a["name"].as_str(),
                                        "avatarUrl": Value::Null,
                                        "url": Value::Null,
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(json!({
                        "oid": oid,
                        "messageHeadline": c["messageHeadline"].as_str().unwrap_or(""),
                        "messageBody": c["messageBody"].as_str().unwrap_or(""),
                        "committedDate": c["committedDate"].as_str().unwrap_or(&now_iso),
                        "authors": authors,
                    }))
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(json!({
        "projectId": project_id,
        "projectTitle": project_title,
        "workspaceRoot": workspace_root,
        "repository": repository,
        "number": number,
        "title": raw["title"].as_str().filter(|s| !s.is_empty()).unwrap_or("Pull Request"),
        "body": raw["body"].as_str().unwrap_or(""),
        "url": raw["url"].as_str().unwrap_or(""),
        "author": map_gh_actor(&raw["author"]),
        "state": pr_state,
        "isDraft": raw["isDraft"].as_bool().unwrap_or(false),
        "mergeable": raw["mergeable"].as_str(),
        "mergeability": mergeability,
        "mergeStateStatus": raw["mergeStateStatus"].as_str(),
        "reviewDecision": raw["reviewDecision"].as_str().filter(|s| !s.is_empty()),
        "additions": raw["additions"].as_u64().unwrap_or(0),
        "deletions": raw["deletions"].as_u64().unwrap_or(0),
        "changedFiles": raw["changedFiles"].as_u64().unwrap_or(0),
        "headBranch": raw["headRefName"].as_str().filter(|s| !s.is_empty()).unwrap_or("HEAD"),
        "baseBranch": raw["baseRefName"].as_str().filter(|s| !s.is_empty()).unwrap_or("main"),
        "createdAt": raw["createdAt"].as_str().unwrap_or(&now_iso),
        "updatedAt": raw["updatedAt"].as_str().unwrap_or(&now_iso),
        "mergedAt": raw["mergedAt"].as_str().filter(|s| !s.is_empty()),
        "closedAt": raw["closedAt"].as_str().filter(|s| !s.is_empty()),
        "maintainerCanModify": raw["maintainerCanModify"].as_bool().unwrap_or(false),
        "reviewers": map_gh_actors(&raw["reviewRequests"]),
        "labels": map_gh_labels(&raw["labels"]),
        "checks": checks,
        "comments": comments,
        "commentsTruncated": false,
        "commentsIncomplete": false,
        "commits": commits,
        "mergeCapabilities": {
            "merge": true,
            "squash": true,
            "rebase": true,
            "deleteBranchOnMerge": false,
        },
        "stack": Value::Null,
        "stackMetadataIncomplete": false,
    }))
}

async fn handle_pull_request_diff(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let repository = &project_repository(state, payload, true).await?;
    let number = payload
        .get("number")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .ok_or_else(|| RpcError::with_code("Missing required field: number", "INVALID_INPUT"))?;

    let out = tokio::time::timeout(
        Duration::from_secs(15),
        no_window_cmd("gh")
            .args(["pr", "diff", &number.to_string(), "--repo", repository])
            .output(),
    )
    .await
    .map_err(|_| RpcError::new("Timed out fetching pull request diff."))?
    .map_err(|e| RpcError::new(format!("Failed to execute gh CLI: {e}")))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(RpcError::new(if stderr.is_empty() {
            "Failed to fetch pull request diff.".to_string()
        } else {
            stderr
        }));
    }
    let raw = String::from_utf8_lossy(&out.stdout).to_string();
    const MAX_DIFF: usize = 2_000_000;
    let (patch, truncated) = if raw.len() > MAX_DIFF {
        let mut end = MAX_DIFF;
        while end > 0 && !raw.is_char_boundary(end) {
            end -= 1;
        }
        (raw[..end].to_string(), true)
    } else {
        (raw, false)
    };
    Ok(json!({ "patch": patch, "truncated": truncated }))
}

async fn handle_pull_request_action(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let project_id = req_str(payload, "projectId")?;
    let repository = &project_repository(state, payload, true).await?;
    let action = req_str(payload, "action")?;
    let number = payload
        .get("number")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .ok_or_else(|| RpcError::with_code("Missing required field: number", "INVALID_INPUT"))?;
    let merge_method = payload.get("mergeMethod").and_then(Value::as_str);
    let (_, workspace_root) = resolve_project_context(state, project_id);

    let num_str = number.to_string();
    let mut args: Vec<&str> = match action {
        "merge" => {
            let mut a = vec!["pr", "merge", &num_str, "--repo", repository];
            match merge_method {
                Some("squash") => a.push("--squash"),
                Some("rebase") => a.push("--rebase"),
                _ => a.push("--merge"),
            }
            a
        }
        "ready" => vec!["pr", "ready", &num_str, "--repo", repository],
        "draft" => vec!["pr", "ready", "--undo", &num_str, "--repo", repository],
        "close" => vec!["pr", "close", &num_str, "--repo", repository],
        "reopen" => vec!["pr", "reopen", &num_str, "--repo", repository],
        other => {
            return Err(RpcError::with_code(
                format!("Unsupported pull request action: {other}"),
                "INVALID_INPUT",
            ));
        }
    };
    let _ = &mut args;

    let out = tokio::time::timeout(
        Duration::from_secs(20),
        no_window_cmd("gh").args(&args).output(),
    )
    .await
    .map_err(|_| RpcError::new("Timed out executing pull request action."))?
    .map_err(|e| RpcError::new(format!("Failed to execute gh CLI: {e}")))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(RpcError::new(if stderr.is_empty() {
            format!("Pull request action '{action}' failed.")
        } else {
            stderr
        }));
    }
    let merge_outcome = if action == "merge" {
        let stdout = String::from_utf8_lossy(&out.stdout).to_lowercase();
        if stdout.contains("queue") || stdout.contains("enqueued") {
            Value::String("enqueued".to_string())
        } else {
            Value::String("merged".to_string())
        }
    } else {
        Value::Null
    };
    Ok(json!({
        "projectId": project_id,
        "repository": repository,
        "number": number,
        "workspaceRoot": workspace_root,
        "mergeOutcome": merge_outcome,
    }))
}

async fn handle_pull_request_comment(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let project_id = req_str(payload, "projectId")?;
    let repository = &project_repository(state, payload, true).await?;
    let body = req_str(payload, "body")?;
    let number = payload
        .get("number")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .ok_or_else(|| RpcError::with_code("Missing required field: number", "INVALID_INPUT"))?;
    let (_, workspace_root) = resolve_project_context(state, project_id);

    let out = tokio::time::timeout(
        Duration::from_secs(15),
        no_window_cmd("gh")
            .args([
                "pr",
                "comment",
                &number.to_string(),
                "--repo",
                repository,
                "--body",
                body,
            ])
            .output(),
    )
    .await
    .map_err(|_| RpcError::new("Timed out posting pull request comment."))?
    .map_err(|e| RpcError::new(format!("Failed to execute gh CLI: {e}")))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(RpcError::new(if stderr.is_empty() {
            "Failed to post pull request comment.".to_string()
        } else {
            stderr
        }));
    }
    Ok(json!({
        "projectId": project_id,
        "repository": repository,
        "number": number,
        "workspaceRoot": workspace_root,
        "mergeOutcome": Value::Null,
    }))
}

fn sanitize_branch_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 40 {
            break;
        }
    }
    out.trim_matches('-').to_string()
}

/// Creates a worktree at `wt_path` from `target_ref` and returns the commit it starts at
/// (TypeScript `GitCore.createDetachedWorktree`). The ref is resolved to a commit first, and
/// copied checkout edits only apply when that commit is the source's HEAD; the edits
/// themselves are copied by the caller with [`copy_working_tree_changes`].
pub(crate) fn create_detached_worktree_sync(
    root: &Path,
    wt_path: &str,
    target_ref: &str,
    new_branch: Option<&str>,
    copy_changes_from: Option<&str>,
    start_from_upstream: bool,
    env: &std::collections::HashMap<String, String>,
) -> Result<String, String> {
    let resolve_commit = |dir: &Path, rev: &str| {
        saint_git::run_git_with_env(
            dir,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{rev}^{{commit}}"),
            ],
            None,
        )
        .map(|out| out.trim().to_string())
        .map_err(|e| e.to_string())
    };
    let local_commit = resolve_commit(root, target_ref)?;
    if let Some(src) = copy_changes_from {
        if resolve_commit(Path::new(src), "HEAD")? != local_commit {
            return Err("Cannot copy checkout changes because the selected ref is not that checkout's HEAD.".to_string());
        }
    }
    let mut effective_ref = target_ref.to_string();
    if start_from_upstream {
        let _ = saint_git::run_git_with_env(root, &["fetch", "origin", target_ref], Some(env));
        let candidate = format!("origin/{target_ref}");
        if saint_git::run_git_with_env(root, &["rev-parse", "--verify", &candidate], None).is_ok() {
            effective_ref = candidate;
        }
    }
    if let Some(parent) = Path::new(wt_path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    saint_git::git_create_detached_worktree(root, wt_path, &effective_ref, new_branch, Some(env))
        .map_err(|e| e.to_string())?;
    if effective_ref == target_ref {
        Ok(local_commit)
    } else {
        resolve_commit(root, &effective_ref)
    }
}

pub(crate) fn default_worktree_path(worktrees_dir: &Path, repo_cwd: &Path, label: &str) -> String {
    let repo_name = repo_cwd
        .file_name()
        .map(|n| sanitize_branch_slug(&n.to_string_lossy()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "repo".to_string());
    let slug = sanitize_branch_slug(label);
    let short = &uuid::Uuid::new_v4().to_string()[..6];
    let dir_name = if slug.is_empty() {
        format!("{repo_name}-{short}")
    } else {
        format!("{repo_name}-{slug}-{short}")
    };
    worktrees_dir.join(dir_name).to_string_lossy().to_string()
}

pub(crate) fn copy_working_tree_changes(src_dir: &Path, dst_dir: &Path) -> bool {
    let Ok(st) = saint_git::git_status(src_dir) else {
        return false;
    };
    if st.entries.is_empty() {
        return false;
    }
    let mut copied = false;
    for entry in st.entries {
        let src_file = src_dir.join(&entry.path);
        let dst_file = dst_dir.join(&entry.path);
        if src_file.is_file() {
            if let Some(parent) = dst_file.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::copy(&src_file, &dst_file).is_ok() {
                copied = true;
            }
        } else if !src_file.exists()
            && dst_file.is_file()
            && std::fs::remove_file(&dst_file).is_ok()
        {
            copied = true;
        }
    }
    copied
}

#[cfg(test)]
mod github_inbox_scope_tests {
    use std::sync::Arc;

    use saint_sqlite::repo_client_ownership::OwnedProjectRow;
    use serde_json::json;

    use super::*;
    use crate::client_access::ClientReadModel;

    const CLIENT_A: &str = "desktop-a-1a2b3c4d";

    fn project(id: &str, owner: Option<&str>) -> OwnedProjectRow {
        OwnedProjectRow {
            id: id.to_string(),
            owner_client_id: owner.map(ToString::to_string),
            workspace_root: format!("/work/{id}"),
            additional_folders: Vec::new(),
        }
    }

    fn inbox() -> Value {
        json!({
            "viewer": "octo",
            "items": [
                { "id": "a1", "projectId": "proj-a" },
                { "id": "b1", "projectId": "proj-b" },
                { "id": "u1", "projectId": "proj-unowned" },
                { "id": "x1" },
            ],
            "errors": [
                { "projectId": "proj-a", "message": "a failed" },
                { "projectId": "proj-b", "message": "b failed" },
            ],
            "repositoryBatches": [
                { "repository": "o/shared", "projectIds": ["proj-a", "proj-b"] },
                { "repository": "o/b-only", "projectIds": ["proj-b"] },
                { "repository": "o/a-only", "projectIds": ["proj-a"] },
            ],
            "rateLimit": null,
            "reviewRequestedCount": 3,
            "reviewRequestedCountIncomplete": true,
        })
    }

    fn state(scoped: bool) -> AppState {
        let mut state = AppState::with_db(None, None);
        let mut config = (*state.config).clone();
        config.client_scoped = scoped;
        state.config = Arc::new(config);
        state
    }

    #[test]
    fn scoped_inbox_keeps_only_the_clients_projects() {
        let model = ClientReadModel {
            projects: vec![
                project("proj-a", Some(CLIENT_A)),
                project("proj-b", Some("desktop-b-5e6f7a8b")),
                project("proj-unowned", None),
            ],
            ..ClientReadModel::default()
        };
        let scoped = scope_github_inbox_to_client(inbox(), &model, CLIENT_A);
        assert_eq!(
            scoped["items"],
            json!([{ "id": "a1", "projectId": "proj-a" }])
        );
        assert_eq!(
            scoped["errors"],
            json!([{ "projectId": "proj-a", "message": "a failed" }])
        );
        assert_eq!(
            scoped["repositoryBatches"],
            json!([
                { "repository": "o/shared", "projectIds": ["proj-a"] },
                { "repository": "o/a-only", "projectIds": ["proj-a"] },
            ])
        );
        // Fields TS passes through unchanged.
        assert_eq!(scoped["viewer"], json!("octo"));
        assert_eq!(scoped["reviewRequestedCount"], json!(3));
        assert_eq!(scoped["reviewRequestedCountIncomplete"], json!(true));
    }

    #[test]
    fn unscoped_server_returns_the_inbox_unchanged() {
        let state = state(false);
        assert_eq!(
            github_inbox_for_client(&state, Some(CLIENT_A), inbox()),
            inbox()
        );
        assert_eq!(github_inbox_for_client(&state, None, inbox()), inbox());
    }

    #[test]
    fn scoped_server_without_owned_projects_returns_nothing() {
        // No database: the empty read model fails closed.
        let state = state(true);
        let scoped = github_inbox_for_client(&state, Some(CLIENT_A), inbox());
        assert_eq!(scoped["items"], json!([]));
        assert_eq!(scoped["errors"], json!([]));
        assert_eq!(scoped["repositoryBatches"], json!([]));
        // A connection without a client key on a scoped server is not filtered (TS
        // `CurrentClientScope` null).
        assert_eq!(github_inbox_for_client(&state, None, inbox()), inbox());
    }
}
