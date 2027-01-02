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

use super::git_actions::{
    checkout,
    new_worktree::{self, NewWorktree},
};
use crate::{
    http_native::{resolve_contained_entry, resolve_contained_path},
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

/// Whether something else has the name `dst`. Where case does not count, `src` itself answers to
/// a name that differs only in case.
fn is_taken(src: &Path, dst: &Path) -> bool {
    let Ok(there) = std::fs::symlink_metadata(dst) else {
        return false;
    };
    let folded = |path: &Path| path.to_string_lossy().to_lowercase();
    let itself = src != dst
        && !there.file_type().is_symlink()
        && folded(src) == folded(dst)
        && matches!((std::fs::canonicalize(src), std::fs::canonicalize(dst)), (Ok(a), Ok(b)) if a == b);
    !itself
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
        {
            self.kill_group();
            self.child.kill().await.map_err(failed)?;
        }
        Ok(())
    }

    /// The managed process is a shell that leads its own process group; killing only the shell
    /// leaves the actual server running.
    #[cfg(not(windows))]
    fn kill_group(&self) {
        if let Some(pid) = self.child.id().and_then(|pid| i32::try_from(pid).ok()) {
            // SAFETY: the child has not been reaped, so its id still names its own group.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

#[cfg(not(windows))]
impl Drop for crate::DevServerProcess {
    fn drop(&mut self) {
        self.kill_group();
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

/// The most of one file `projects.readFile` sends (TypeScript `DEFAULT_READ_FILE_MAX_BYTES`).
const READ_FILE_MAX_BYTES: u64 = 1_000_000;

/// The start of a text file, as `projects.readFile` answers it. A binary file is refused: shown as
/// text, a document or an archive is one endless line that hangs the editor. A file cut short
/// carries no version, so nothing can save over the rest of it.
fn read_text_file(target: &Path, max_bytes: u64) -> std::io::Result<Value> {
    use std::io::{Error, ErrorKind::InvalidData, Read};
    let info = std::fs::metadata(target)?;
    if !info.is_file() {
        return Err(Error::new(InvalidData, "Path is not a file."));
    }
    let mut bytes = Vec::with_capacity(info.len().min(max_bytes) as usize);
    let mut file = std::fs::File::open(target)?.take(max_bytes);
    file.read_to_end(&mut bytes)?;
    if bytes.contains(&0) {
        return Err(Error::new(InvalidData, "File appears to be binary."));
    }
    let bom = bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
    let text = &bytes[if bom { 3 } else { 0 }..];
    if info.len() > bytes.len() as u64 {
        return Ok(json!({
            "contents": String::from_utf8_lossy(text),
            "truncated": true,
            "version": null,
            "encoding": null,
            "lineEnding": null,
        }));
    }
    let contents = std::str::from_utf8(text).map_err(|_| {
        Error::new(InvalidData, "File encoding is not supported for text editing.")
    })?;
    let crlf = contents.matches("\r\n").count();
    let lone = |byte| text.iter().filter(|b| **b == byte).count() > crlf;
    let line_ending = match (crlf > 0, lone(b'\n'), lone(b'\r')) {
        (true, false, false) => "crlf",
        (false, false, true) => "cr",
        (false, _, false) => "lf",
        _ => "mixed",
    };
    Ok(json!({
        "contents": contents,
        "truncated": false,
        "version": file_version_sha256(&bytes),
        "encoding": if bom { "utf8-bom" } else { "utf8" },
        "lineEnding": line_ending,
    }))
}

/// How much of a binary file one part shows as a hex dump: 16 bytes a line.
const HEX_PART_BYTES: u64 = 64 * 1024;

/// One part of a file of any size and kind, only to look at: text as it is, anything else as a
/// hex dump. A character that crosses the border belongs to the part it starts in.
fn read_file_part(target: &Path, index: u64) -> std::io::Result<Value> {
    use std::io::{Error, ErrorKind::InvalidData, Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(target)?;
    let info = file.metadata()?;
    if !info.is_file() {
        return Err(Error::new(InvalidData, "Path is not a file."));
    }
    let mut read = |start: u64, length: u64| -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        file.seek(SeekFrom::Start(start))?;
        file.by_ref().take(length).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let head = read(0, 8 * 1024)?;
    let utf16 = head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]);
    let binary = head.contains(&0) && !utf16;
    let size = if binary { HEX_PART_BYTES } else { READ_FILE_MAX_BYTES };
    let count = info.len().div_ceil(size).max(1);
    let index = index.min(count - 1);
    let start = index * size;
    let contents = if binary {
        hex_dump(start, &read(start, size)?)
    } else if utf16 {
        let little = head[0] == 0xFF;
        let units = read(start, size)?;
        let units = units.chunks_exact(2).map(|pair| {
            let pair = [pair[0], pair[1]];
            if little { u16::from_le_bytes(pair) } else { u16::from_be_bytes(pair) }
        });
        String::from_utf16_lossy(&units.collect::<Vec<_>>())
    } else {
        let bytes = read(start, size + 3)?;
        let continues = |at: &usize| bytes.get(*at).is_some_and(|byte| byte & 0xC0 == 0x80);
        let first = if index == 0 { 0 } else { (0..3).take_while(continues).count() };
        let end = bytes.len().min(size as usize);
        let end = end + (end..end + 3).take_while(continues).count();
        String::from_utf8_lossy(&bytes[first.min(end)..end]).into_owned()
    };
    Ok(json!({
        "contents": contents.trim_start_matches('\u{feff}'),
        "truncated": count > 1,
        "version": null,
        "encoding": null,
        "lineEnding": null,
        "part": { "index": index, "count": count, "size": info.len(), "binary": binary },
    }))
}

fn hex_dump(start: u64, bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut dump = String::with_capacity(bytes.len() * 5);
    for (row, line) in bytes.chunks(16).enumerate() {
        let _ = write!(dump, "{:08x} ", start + row as u64 * 16);
        for at in 0..16 {
            let _ = match line.get(at) {
                Some(byte) => write!(dump, " {byte:02x}"),
                None => write!(dump, "   "),
            };
        }
        let shown = line.iter().map(|byte| match byte {
            0x20..=0x7e => *byte as char,
            _ => '.',
        });
        let _ = writeln!(dump, "  {}", shown.collect::<String>());
    }
    dump
}

fn req_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::new(format!("Missing required field: {key}")))
}

/// Worktree mode would isolate only the first folder while the others are edited live.
/// TypeScript `makeProjectWorktreeGuard`; the text is `PROJECT_FOLDERS_WORKTREE_ISSUE`.
fn refuse_multi_folder_worktree(state: &AppState, cwd: &str) -> Result<(), RpcError> {
    let Some(db) = &state.db else {
        return Ok(());
    };
    let projects = db.lock().unwrap().list_projects_json();
    let projects = projects.map_err(|error| RpcError::new(error.to_string()))?;
    let real = |path: &str| std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
    let cwd = real(cwd);
    let several = projects.iter().any(|project| {
        project["additionalFolders"].as_array().is_some_and(|folders| !folders.is_empty())
            && project["workspaceRoot"].as_str().is_some_and(|root| real(root) == cwd)
    });
    if several {
        return Err(RpcError::new(
            "Worktree mode supports only single-folder projects. Use Local mode for this multi-folder project.",
        ));
    }
    Ok(())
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
            let inside = rel_prefix.map_or_else(String::new, |rel| format!("{}/", rel.replace('\\', "/")));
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
                // Not from `root`: `target_dir` has its links resolved, and on Windows `\\?\` in front.
                let below = entry.path().strip_prefix(&target_dir).unwrap_or(entry.path());
                let rel = format!("{inside}{}", below.to_string_lossy().replace('\\', "/"));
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
            if payload.get("markIgnored").and_then(Value::as_bool) == Some(true) {
                let folder = root.join(rel_prefix.unwrap_or_default());
                entries = tokio::task::spawn_blocking(move || {
                    let path_of = |entry: &Value| {
                        let path = entry["path"].as_str().unwrap_or_default();
                        path.strip_prefix(&inside).unwrap_or(path).to_string()
                    };
                    let paths: Vec<String> = entries.iter().map(path_of).collect();
                    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
                    let ignored = saint_git::git_ignored_paths(&folder, &paths);
                    for (entry, path) in entries.iter_mut().zip(paths) {
                        if ignored.contains(path) {
                            entry["ignored"] = json!(true);
                        }
                    }
                    entries
                })
                .await
                .map_err(|e| RpcError::new(e.to_string()))?;
            }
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
                .map_or(READ_FILE_MAX_BYTES, |n| n.clamp(1, READ_FILE_MAX_BYTES));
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
            let symlink = std::fs::symlink_metadata(&target)
                .is_ok_and(|meta| meta.file_type().is_symlink());
            let part = payload.get("part").and_then(Value::as_u64);
            let read = move || match part {
                Some(index) => read_file_part(&target, index),
                None => read_text_file(&target, max_bytes),
            };
            let mut file = tokio::task::spawn_blocking(read)
                .await
                .map_err(|e| RpcError::new(e.to_string()))?
                .map_err(|e| {
                    let message = format!("Failed to read {rel}: {e}");
                    // Each system words a missing file differently; the app reads the code.
                    if e.kind() == std::io::ErrorKind::NotFound {
                        return RpcError::with_code(message, "ENOENT");
                    }
                    RpcError::new(message)
                })?;
            file["relativePath"] = json!(rel);
            file["symlink"] = json!(symlink);
            Ok(file)
        }
        "projects.writeFile" => {
            let cwd = req_str(&payload, "cwd")?;
            let rel = req_str(&payload, "relativePath")?;
            // Without them this would empty the file.
            let contents = payload
                .get("contents")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new("contents is required"))?;
            let expected_version = payload
                .get("expectedVersion")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let encoding = payload.get("encoding").and_then(Value::as_str);
            let line_ending = payload.get("lineEnding").and_then(Value::as_str);
            let target = resolve_contained_path(Path::new(cwd), rel).map_err(RpcError::new)?;
            let _writing = saint_fast_tools::paths::lock_workspace_writes();
            if let Some(expected) = expected_version {
                match std::fs::read(&target) {
                    Ok(existing) => {
                        let actual = file_version_sha256(&existing);
                        if actual != expected {
                            return Err(RpcError::with_code(
                                "File changed on disk. Reload before saving.",
                                // `WORKSPACE_FILE_WRITE_CONFLICT_CODE` in packages/shared.
                                "WORKSPACE_FILE_CONFLICT",
                            ));
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        return Err(RpcError::with_code(
                            "File was deleted on disk. Reload before saving.",
                            "WORKSPACE_FILE_DELETED",
                        ));
                    }
                    Err(err) => {
                        return Err(RpcError::new(format!("Failed to read {rel}: {err}")));
                    }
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
                std::fs::create_dir_all(parent)
                    .map_err(|e| RpcError::new(format!("Failed to write {rel}: {e}")))?;
            }
            #[cfg(unix)]
            let mode = std::fs::metadata(&target).ok().map(|meta| {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode()
            });
            #[cfg(not(unix))]
            let mode = None;
            // Whole or not at all: a preview may read the file at any moment.
            saint_fast_tools::paths::write_workspace_file_atomic(&target, &bytes, mode)
                .map_err(|e| RpcError::new(format!("Failed to write {rel}: {}", e.message)))?;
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
            let src = resolve_contained_entry(root, rel).map_err(RpcError::new)?;
            let kind = if std::fs::symlink_metadata(&src)
                .map(|m| m.is_dir())
                .unwrap_or(false)
            {
                "directory"
            } else {
                "file"
            };
            let dst = src.parent().unwrap_or(root).join(new_name);
            if is_taken(&src, &dst) {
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
            let src = resolve_contained_entry(root, src_rel).map_err(RpcError::new)?;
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
            let dst = resolve_contained_entry(root, &dst_rel).map_err(RpcError::new)?;
            if is_taken(&src, &dst) {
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
            let target = resolve_contained_entry(Path::new(cwd), rel).map_err(RpcError::new)?;
            let meta = std::fs::symlink_metadata(&target)
                .map_err(|_| RpcError::with_code(format!("Entry not found: {rel}"), "NOT_FOUND"))?;
            let is_dir = meta.is_dir() && !meta.file_type().is_symlink();
            let kind = if is_dir { "directory" } else { "file" };
            if is_dir {
                std::fs::remove_dir_all(&target).map_err(|e| RpcError::new(e.to_string()))?;
            } else {
                let removed = std::fs::remove_file(&target);
                // Windows removes a link to a folder as a folder, which leaves the folder alone.
                #[cfg(windows)]
                let removed = match removed {
                    Err(_) if meta.file_type().is_symlink() => std::fs::remove_dir(&target),
                    removed => removed,
                };
                removed.map_err(|e| RpcError::new(e.to_string()))?;
            }
            Ok(json!({ "relativePath": rel, "kind": kind }))
        }
        "projects.discoverScripts" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let depth = payload.get("depth").and_then(Value::as_u64);
            let targets = tokio::task::spawn_blocking(move || {
                super::project_scripts::discover(Path::new(&cwd), depth)
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?;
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
            #[cfg(windows)]
            let mut cmd = super::features::flow_gate::gate_command(&command);
            #[cfg(not(windows))]
            let mut cmd = {
                // Not a login shell: `/etc/profile` may reset the PATH the server already read from
                // the user's own shell, and with it lose npm, bun or node.
                let mut c = no_window_cmd("sh");
                c.args(["-c", &command]);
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
            #[cfg(not(windows))]
            cmd.process_group(0);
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
            let target = req_str(&payload, "cwd")?;
            crate::editors::open(req_str(&payload, "editor")?, target)?;
            Ok(Value::Null)
        }

        // --- Git ---
        "git.status" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            let result = tokio::task::spawn_blocking(move || {
                let cwd_path = Path::new(&cwd);
                let Ok(st) = saint_git::git_workspace_status(cwd_path) else {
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
                    let new_files = st.entries.iter().filter(|e| e.status == "untracked");
                    saint_git::git_per_file_numstat(cwd_path, new_files.map(|e| e.path.as_str()))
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
            checkout::checkout(cwd, branch)?;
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
                    .map_err(|e| RpcError::exception("Error", checkout::pull_error(e)))?;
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
            const MAX_DIFF_BYTES: usize = 2_000_000;
            let diff = tokio::task::spawn_blocking(move || {
                saint_git::git_read_working_tree_diff(
                    Path::new(&cwd),
                    &scope,
                    compare_ref.as_deref(),
                    file_path.as_deref(),
                    MAX_DIFF_BYTES,
                )
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()))?
            .map_err(|e| RpcError::new(e.to_string()))?;
            Ok(json!({ "patch": diff.patch, "truncated": diff.truncated }))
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
                saint_git::git_working_tree_diff_stats(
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
            checkout::stash_and_checkout(cwd, branch)?;
            Ok(Value::Null)
        }
        "git.createWorktree" => {
            refuse_multi_folder_worktree(&state, req_str(&payload, "cwd")?)?;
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
            let target_mode = req_str(&payload, "targetMode")?.to_string();
            let text = |key: &str| {
                let value = payload.get(key).and_then(Value::as_str).map(str::trim);
                value.filter(|value| !value.is_empty()).map(ToString::to_string)
            };
            let request = super::git_actions::ThreadHandoff {
                cwd: req_str(&payload, "cwd")?.to_string(),
                to_local: target_mode == "local",
                current_branch: text("currentBranch"),
                worktree_path: text("worktreePath"),
                associated_path: text("associatedWorktreePath"),
                associated_branch: text("associatedWorktreeBranch"),
                associated_ref: text("associatedWorktreeRef"),
                preferred_local_branch: text("preferredLocalBranch"),
                preferred_base: text("preferredWorktreeBaseBranch"),
                preferred_name: text("preferredNewWorktreeName"),
            };
            let command_id =
                text("commandId").unwrap_or_else(|| format!("handoff-{}", uuid::Uuid::new_v4()));
            let save = {
                let (state, command_id) = (state.clone(), command_id.clone());
                let (thread_id, input) = (thread_id.clone(), payload.to_string());
                move |phase: &str, result: Option<&str>| -> Result<(), RpcError> {
                    let Some(db) = &state.db else { return Ok(()) };
                    let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    db.upsert_git_handoff_operation(&command_id, &thread_id, &input, phase, result)
                        .map_err(|e| RpcError::new(e.to_string()))
                }
            };
            let known = state.db.as_ref().and_then(|db| {
                let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                db.get_git_handoff_operation(&command_id).ok().flatten()
            });
            let known = known.and_then(|(phase, _, result)| {
                Some((phase, serde_json::from_str::<Value>(&result?).ok()?))
            });
            let result = match known {
                Some((phase, result)) if phase == "completed" => return Ok(result),
                // Git is done already, so only the thread still has to follow.
                Some((phase, result)) if phase == "git_applied" => result,
                _ => {
                    save("pending", None)?;
                    // An idle Claude process in the worktree would keep its folder in use on Windows.
                    if let Some(path) = request.worktree_path.as_ref().filter(|_| request.to_local) {
                        state.claude_processes.release_dir(Path::new(path)).await;
                    }
                    let worktrees_dir = state.config.worktrees_dir.clone();
                    let save = save.clone();
                    // The end is recorded where git runs, also when nobody waits for the answer.
                    let moved = tokio::task::spawn_blocking(move || {
                        let note = |journal: &super::git_actions::HandoffJournal| {
                            let journal = json!({ "journal": journal }).to_string();
                            save("pending", Some(&journal)).map_err(|error| error.message)
                        };
                        let moved =
                            super::git_actions::handoff_thread(&request, &worktrees_dir, &note);
                        // The files have moved. Without this row a restart could not finish the
                        // move, but the thread can still follow them now.
                        let saved = match &moved {
                            Ok(result) => save("git_applied", Some(&result.to_string())),
                            Err(_) => save("uncertain", None),
                        };
                        if let Err(error) = saved {
                            tracing::warn!(error = %error.message, "Could not record a handoff");
                        }
                        moved
                    })
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|moved| moved);
                    moved.map_err(|message| RpcError::exception("Error", message))?
                }
            };
            follow_handoff(&state, &thread_id, &result).await?;
            if let Err(error) = save("completed", Some(&result.to_string())) {
                tracing::warn!(error = %error.message, "Could not record a finished handoff");
            }
            Ok(result)
        }
        "git.preparePullRequestThread" => {
            super::git_actions::prepare_pull_request_thread(&state, &payload, scope_ref).await
        }
        "git.githubRepository" => {
            let cwd = req_str(&payload, "cwd")?.to_string();
            // A folder that is no repository has none.
            let found = github_repositories(&cwd).await.unwrap_or_default();
            let parsed = found.into_iter().next();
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
                let url = pr_obj["url"].as_str().unwrap_or_default();
                let number = pr_obj["number"].as_i64().unwrap_or_default();
                // `https://github.com/<owner>/<name>/pull/<number>`
                let repository = crate::pr_auto_fix::normalize_github_pull_request_url(url)
                    .and_then(|url| {
                        let path = url.strip_prefix("https://github.com/")?;
                        Some(path.split_once("/pull/")?.0.to_string())
                    });
                let threads = match repository {
                    Some(repository) => {
                        crate::github::review_comments(&state, &cwd, &repository, number).await
                    }
                    None => Err(format!(
                        "Could not determine the repository from the pull request URL: {url}"
                    )),
                };
                let (threads, error) = match threads {
                    Ok(threads) => (threads, None),
                    Err(error) => (Default::default(), Some(error)),
                };
                Ok(json!({
                    "pullRequest": pr_obj,
                    "checks": crate::github::shape::checks(&raw),
                    "comments": threads.comments,
                    "commentsTruncated": threads.truncated,
                    "commentsError": error,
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
            let result = Box::pin(state.github.list(&state, &payload)).await?;
            Ok(github_inbox_for_client(&state, scope_ref, result))
        }
        "githubInbox.issueDetail" => Ok(Box::pin(state.github.issue_detail(&state, &payload)).await?),
        "githubInbox.issueComment" => Ok(Box::pin(state.github.issue_comment(&state, &payload)).await?),
        "pullRequests.detail" => Ok(Box::pin(state.github.detail(&state, &payload)).await?),
        "pullRequests.diff" => Ok(Box::pin(state.github.diff(&state, &payload)).await?),
        "pullRequests.action" => Ok(Box::pin(state.github.action(&state, &payload)).await?),
        "pullRequests.comment" => Ok(Box::pin(state.github.pull_request_comment(&state, &payload)).await?),
        "pullRequests.setPinned" => {
            let is_pinned = payload
                .get("isPinned")
                .and_then(Value::as_bool)
                .ok_or_else(|| RpcError::with_code("Missing isPinned.", "INVALID_INPUT"))?;
            let db = state
                .db
                .as_ref()
                .ok_or_else(|| RpcError::new("Saint database unavailable."))?;
            // Clearing a pin stays possible after its remote was removed.
            let target = state.github.target(&state, &payload, !is_pinned).await?;
            let pinned = db
                .lock()
                .map_err(|_| RpcError::new("Saint database unavailable."))?
                .set_pull_request_pin(
                    &target.project.id,
                    &target.repository,
                    target.number,
                    is_pinned,
                )
                .map_err(|e| RpcError::new(format!("Failed to persist pin: {e}")))?;
            if !pinned {
                return Err(RpcError::exception(
                    "Error",
                    format!(
                        "A project can pin at most {} pull requests.",
                        saint_sqlite::MAX_PROJECT_PINS
                    ),
                ));
            }
            let mut result = target.result();
            result["isPinned"] = is_pinned.into();
            Ok(result)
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

/// The project's GitHub repositories, the one it works with first: where its branch is
/// pushed, then `origin`, then its other remotes. An error says the list is not complete.
pub(crate) async fn github_repositories(cwd: &str) -> Result<Vec<Value>, String> {
    let ask = |args: Vec<String>| async move {
        let output = tokio::time::timeout(
            Duration::from_secs(10),
            no_window_cmd("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .kill_on_drop(true)
                .output(),
        );
        let output = output
            .await
            .map_err(|_| "git did not answer in time.".to_string())?
            .map_err(|error| error.to_string())?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Ok::<_, String>((output.status.code(), stdout, stderr))
    };
    let words = |args: &[&str]| args.iter().map(|arg| (*arg).to_string()).collect();
    // Fails outside a repository, and is empty on a detached or unborn branch.
    let branch = match ask(words(&["branch", "--show-current"])).await? {
        (Some(0), branch, _) => branch.trim().to_string(),
        (code, _, stderr) => return Err(failed_git("branch", code, stderr)),
    };
    let of_branch = match branch.as_str() {
        "" => String::new(),
        branch => format!("branch\\.{}\\.remote|", regex::escape(branch)),
    };
    let keys = format!("^({of_branch}remote\\.pushDefault|remote\\..*\\.url)$");
    let config = match ask(words(&["config", "--null", "--get-regexp", &keys])).await? {
        (Some(0), config, _) => config,
        // No key matches: a repository without remotes.
        (Some(1), out, stderr) if out.is_empty() && stderr.is_empty() => out,
        (code, _, stderr) => return Err(failed_git("config", code, stderr)),
    };
    let (mut pushed_to, mut push_default) = (None, None);
    let mut remotes: std::collections::BTreeMap<String, String> = Default::default();
    let branch_key = format!("branch.{branch}.remote").to_lowercase();
    for (key, value) in config.split('\0').filter_map(|it| it.split_once('\n')) {
        let value = value.trim().to_string();
        let lower = key.to_lowercase();
        if value.is_empty() || value == "." {
            continue;
        } else if !branch.is_empty() && lower == branch_key {
            pushed_to = Some(value);
        } else if lower == "remote.pushdefault" {
            push_default = Some(value);
        } else if lower.starts_with("remote.") && lower.ends_with(".url") {
            let name = key["remote.".len()..key.len() - ".url".len()].to_string();
            remotes.entry(name).or_insert(value);
        }
    }
    let first = [pushed_to, push_default, Some("origin".to_string())];
    let names = first.into_iter().flatten().chain(remotes.keys().cloned());
    let mut found: Vec<Value> = Vec::new();
    let mut seen = HashSet::new();
    for name in names {
        let Some(url) = remotes.get(&name).filter(|_| seen.insert(name.clone())) else {
            continue;
        };
        let repository = match parse_github_remote(url) {
            Some(repository) => Some(repository),
            // Expands an `insteadOf` alias such as `gh:owner/name`.
            None => match ask(words(&["remote", "get-url", &name])).await? {
                (Some(0), url, _) => parse_github_remote(&url),
                (code, _, stderr) => return Err(failed_git("remote", code, stderr)),
            },
        };
        let key = |repository: &Value| repository["nameWithOwner"].as_str().map(str::to_lowercase);
        if let Some(repository) = repository {
            if !found.iter().any(|known| key(known) == key(&repository)) {
                found.push(repository);
            }
        }
    }
    Ok(found)
}

fn failed_git(command: &str, code: Option<i32>, stderr: String) -> String {
    match (stderr.is_empty(), code) {
        (false, _) => stderr,
        (true, Some(code)) => format!("git {command} failed with exit code {code}."),
        (true, None) => format!("git {command} was stopped."),
    }
}

/// The GitHub repository a remote address leads to. An address with a login in it is not
/// recognized, so the login cannot spread.
pub(crate) fn parse_github_remote(remote: &str) -> Option<Value> {
    let trimmed = remote.trim();
    let slug = [
        "git@github.com:",
        "ssh://git@github.com/",
        "https://github.com/",
        "git://github.com/",
    ]
    .iter()
    .find_map(|prefix| {
        let start = trimmed.get(..prefix.len())?;
        start
            .eq_ignore_ascii_case(prefix)
            .then(|| &trimmed[prefix.len()..])
    })?;
    let slug = slug.strip_suffix('/').unwrap_or(slug);
    let slug = match slug.len().checked_sub(4).and_then(|at| slug.get(at..)) {
        Some(end) if end.eq_ignore_ascii_case(".git") => &slug[..slug.len() - 4],
        _ => slug,
    };
    crate::pr_auto_fix::is_valid_github_repo_name_with_owner(slug).then(|| {
        json!({
            "nameWithOwner": slug,
            "url": format!("https://github.com/{slug}"),
        })
    })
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

/// Closes the tracked project run behind a local server that was just stopped (TypeScript
/// `stopLocalServerAndTrackedProjectRun`): by process first, then by folder for tools whose
/// listening child hides the original process.
pub(crate) async fn forget_dev_server_of(
    state: &Arc<AppState>,
    server: &crate::local_servers::LocalServer,
) {
    let project_id = {
        let servers = state.dev_servers.lock().await;
        let by_process = servers.values().find(|run| {
            run.child
                .id()
                .is_some_and(|pid| pid == server.pid || Some(pid) == server.ppid)
        });
        let by_folder = || {
            let folder = Path::new(server.cwd.as_deref()?);
            servers.values().find(|run| folder.starts_with(&run.cwd))
        };
        by_process.or_else(by_folder).map(|run| run.id.clone())
    };
    if let Some(project_id) = project_id {
        let payload = json!({ "projectId": project_id });
        if let Err(error) = handle(state.clone(), "projects.stopDevServer", payload).await {
            tracing::warn!(%project_id, message = %error.message, "Could not close the dev server run");
        }
    }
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
                super::git_actions::stream(state, payload, request_id, out_tx, client_scope).await;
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
                crate::github::provision(state, payload, request_id, out_tx, client_scope).await;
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
                &state.config.worktrees_dir,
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

    if let Err(error) = refuse_multi_folder_worktree(&state, &cwd) {
        let _ = out_tx.send(encode_exit_err(&request_id, &error)).await;
        return;
    }

    let cwd_c = cwd.clone();
    let wt_c = wt_path.clone();
    let ref_c = target_ref.clone();
    let nb_c = new_branch.clone();
    let env_c = gitlab_env.clone();
    let (copying_tx, copying_request) = (out_tx.clone(), request_id.clone());
    let copying = json!({
        "progressId": progress_id,
        "kind": "phase_started",
        "phase": "copy-changes",
    });
    let create_res = tokio::task::spawn_blocking(move || {
        let new = NewWorktree {
            root: Path::new(&cwd_c),
            path: Path::new(&wt_c),
            target_ref: &ref_c,
            new_branch: nb_c.as_deref(),
            copy_changes_from: copy_changes_from.as_deref().map(Path::new),
            start_from_upstream,
            env: &env_c,
        };
        new_worktree::create(&new, || {
            let _ = copying_tx.blocking_send(encode_chunk(&copying_request, copying));
        })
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

pub(super) async fn fetch_gh_pr_view(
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
        "number,title,url,baseRefName,headRefName,state,isDraft,mergeable,additions,deletions,changedFiles,statusCheckRollup,isCrossRepository,headRepository,headRepositoryOwner".to_string(),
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

pub(super) fn map_gh_resolved_pr(raw: &Value) -> Value {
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

/// Points a thread at the folder its files were moved to, or its next turn runs in the wrong one.
async fn follow_handoff(
    state: &std::sync::Arc<AppState>,
    thread_id: &str,
    result: &Value,
) -> Result<(), RpcError> {
    crate::rpc::orchestration::dispatch_command(
        state.clone(),
        json!({
            "type": "thread.meta.update",
            "threadId": thread_id,
            "branch": result["branch"],
            "worktreePath": result["worktreePath"],
            "envMode": result["targetMode"],
            "associatedWorktreePath": result["associatedWorktreePath"],
            "associatedWorktreeBranch": result["associatedWorktreeBranch"],
            "associatedWorktreeRef": result["associatedWorktreeRef"],
        }),
    )
    .await
    .map(drop)
}

/// Finishes the handoffs whose files moved before the previous server ended. Runs before any turn
/// starts.
pub async fn finish_handoffs(state: &std::sync::Arc<AppState>) {
    let Some(db) = &state.db else { return };
    let lock = || db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let cut_off = lock().git_handoffs_in("pending").unwrap_or_else(|error| {
        tracing::warn!(%error, "Could not look for handoffs that were cut off");
        Vec::new()
    });
    for (command_id, thread_id, input, notes) in cut_off {
        use super::git_actions::{recover_handoff, HandoffJournal, Recovered};
        let journal = serde_json::from_str::<Value>(&notes).and_then(|mut notes| {
            serde_json::from_value::<HandoffJournal>(notes["journal"].take())
        });
        let Ok(journal) = journal else { continue };
        let recovered = tokio::task::spawn_blocking(move || recover_handoff(&journal)).await;
        let (phase, result) = match recovered {
            Ok(Recovered::Moved(result)) => ("git_applied", Some(result.to_string())),
            Ok(Recovered::Back(text)) => {
                crate::rpc::orchestration::emit_activity(
                    state,
                    &thread_id,
                    "",
                    "info",
                    "runtime.warning",
                    "Handoff did not finish",
                    json!({ "message": text }),
                );
                ("uncertain", None)
            }
            Ok(Recovered::Untouched) => ("uncertain", None),
            Err(error) => {
                tracing::warn!(%error, thread_id, "Could not make good a handoff");
                continue;
            }
        };
        let saved = lock().upsert_git_handoff_operation(
            &command_id,
            &thread_id,
            &input,
            phase,
            result.as_deref(),
        );
        if let Err(error) = saved {
            tracing::warn!(%error, thread_id, "Could not record a recovered handoff");
        }
    }
    let unfinished = lock().git_handoffs_in("git_applied");
    let unfinished = match unfinished {
        Ok(unfinished) => unfinished,
        Err(error) => {
            tracing::warn!(%error, "Could not look for unfinished handoffs");
            return;
        }
    };
    for (command_id, thread_id, input, result) in unfinished {
        let Ok(moved) = serde_json::from_str::<Value>(&result) else {
            continue;
        };
        if let Err(error) = follow_handoff(state, &thread_id, &moved).await {
            tracing::warn!(thread_id, error = %error.message, "Could not finish a handoff");
            continue;
        }
        let saved = lock().upsert_git_handoff_operation(
            &command_id,
            &thread_id,
            &input,
            "completed",
            Some(&result),
        );
        if let Err(error) = saved {
            tracing::warn!(%error, thread_id, "Could not record a finished handoff");
        }
    }
}

#[cfg(test)]
mod handoff_recovery_tests {
    use super::*;

    /// The server ended between moving the files and pointing the thread at them.
    #[tokio::test]
    async fn a_thread_follows_its_files_after_a_restart_or_a_retry() {
        let (state, _root) = crate::rpc::features::tests::test_state();
        let now = "2026-01-01T00:00:00.000Z";
        let db = || state.db.as_ref().unwrap().lock().unwrap();
        let moved = |branch: &str| {
            json!({ "targetMode": "local", "branch": branch, "worktreePath": null,
                "associatedWorktreePath": "/wt/a", "associatedWorktreeBranch": branch,
                "associatedWorktreeRef": null })
            .to_string()
        };
        for id in ["restarted", "retried", "moved-on"] {
            db().upsert_thread(
                id, "p-1", id, r#"{"provider":"codex","model":"m"}"#, "full-access", "default",
                Some("old"), Some("/wt/a"), "worktree", now, now,
            )
            .unwrap();
            let result = moved("feature");
            db().upsert_git_handoff_operation(id, id, "{}", "git_applied", Some(&result)).unwrap();
        }
        db().upsert_git_handoff_operation("later", "moved-on", "{}", "completed", Some(&moved("x")))
            .unwrap();
        let place = |id: &str| {
            let thread = db().get_thread_json(id).unwrap().unwrap();
            (thread["branch"].clone(), thread["worktreePath"].clone(), thread["envMode"].clone())
        };
        let there = (json!("feature"), Value::Null, json!("local"));

        // The same command again does not touch Git: its folder does not even exist.
        let retry = json!({ "commandId": "retried", "threadId": "retried", "targetMode": "local",
            "cwd": "/no/such/folder", "worktreePath": "/wt/a" });
        handle_with_scope(state.clone(), "git.handoffThread", retry, None).await.unwrap();
        assert_eq!(place("retried"), there);

        finish_handoffs(&state).await;
        assert_eq!(place("restarted"), there);
        assert_eq!(place("moved-on").0, "old");
        assert!(db().git_handoffs_in("git_applied").unwrap().is_empty());
        // A failed handoff is over; the next server does not touch it again.
        let fails = json!({ "commandId": "fails", "threadId": "restarted", "targetMode": "local",
            "cwd": "/no/such/folder", "worktreePath": "/wt/a" });
        handle_with_scope(state.clone(), "git.handoffThread", fails, None)
            .await
            .unwrap_err();
        let phase = db().get_git_handoff_operation("fails").unwrap().unwrap().0;
        assert_eq!(phase, "uncertain");
    }
}

#[cfg(test)]
mod write_file_tests {
    use super::*;

        async fn save(
        state: &Arc<AppState>,
        cwd: &Path,
        contents: &str,
        version: &str,
    ) -> Result<Value, RpcError> {
        let payload = json!({ "cwd": cwd, "relativePath": "a.txt", "contents": contents,
            "expectedVersion": version });
        handle_with_scope(state.clone(), "projects.writeFile", payload, None).await
    }

    /// Everyone read the same version; only the first to save may win, and nobody sees half a file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn only_one_of_several_saves_of_the_same_version_wins() {
        let (state, root) = crate::rpc::features::tests::test_state();
        let root: &Path = root.as_ref();
        let file = root.join("a.txt");
        let body = |letter: char| letter.to_string().repeat(2_000_000);
        for round in 0..15 {
            std::fs::write(&file, body('o')).unwrap();
            let version = file_version_sha256(&std::fs::read(&file).unwrap());
            let mut saves = tokio::task::JoinSet::new();
            for letter in ['a', 'b', 'c', 'd'] {
                let (state, root, version) = (state.clone(), root.to_path_buf(), version.clone());
                let contents = body(letter);
                saves.spawn(async move { save(&state, &root, &contents, &version).await });
            }
            // An agent's edit of the same version goes through the fast tools instead.
            let agent = {
                let (cwd, contents) = (root.to_string_lossy().into_owned(), body('e'));
                let etag = saint_fast_tools::hashline::compute_file_etag(body('o').as_bytes());
                tokio::task::spawn_blocking(move || {
                    use saint_fast_tools::write::*;
                    let request = FastToolsWriteFileRequest {
                        cwd,
                        path: "a.txt".to_string(),
                        content: contents,
                        overwrite: None,
                        create_dirs: None,
                        etag: Some(etag),
                    };
                    matches!(execute_write_file(&request), Ok(FastToolsWriteFileResponse::Applied { .. }))
                })
            };
            let mut won = 0;
            while !saves.is_empty() {
                let seen = std::fs::read(&file).unwrap();
                assert_eq!(seen.len(), 2_000_000, "round {round}: half a file was visible");
                match saves.join_next().await.unwrap().unwrap() {
                    Ok(_) => won += 1,
                    Err(error) => assert_eq!(error.code.as_deref(), Some("WORKSPACE_FILE_CONFLICT")),
                }
            }
            won += usize::from(agent.await.unwrap());
            assert_eq!(won, 1, "round {round}: a save was lost");
        }
        assert_eq!(std::fs::read_dir(root).unwrap().flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp")).count(), 0);
    }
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

    #[tokio::test]
    async fn the_repository_a_project_works_with_comes_first() {
        let root = super::super::Scratch::create("github-remotes-test").unwrap();
        let cwd = root.0.to_string_lossy().into_owned();
        let git = |args: &[&str]| {
            let done = std::process::Command::new("git").arg("-C").arg(&cwd).args(args).status();
            assert!(done.unwrap().success());
        };
        let found = || async {
            let found = github_repositories(&cwd).await.unwrap();
            let names = found.iter().map(|one| one["nameWithOwner"].as_str().unwrap().to_string());
            names.collect::<Vec<_>>()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["remote", "add", "upstream", "https://github.com/them/app.git"]);
        assert_eq!(found().await, ["them/app"]);
        git(&["remote", "add", "origin", "git@github.com:me/app.git"]);
        git(&["remote", "add", "copy", "https://github.com/Me/App"]);
        git(&["remote", "add", "lab", "https://gitlab.com/me/app"]);
        assert_eq!(found().await, ["me/app", "them/app"]);
        git(&["config", "branch.main.remote", "upstream"]);
        assert_eq!(found().await, ["them/app", "me/app"]);
    }

    fn state(scoped: bool) -> AppState {
        let mut state = AppState::with_db(None, None);
        let mut config = (*state.config).clone();
        config.client_scoped = scoped;
        state.config = Arc::new(config);
        state
    }

    fn read_scratch(bytes: &[u8], max_bytes: u64) -> std::io::Result<Value> {
        let file = tempfile_with(bytes);
        let read = read_text_file(&file, max_bytes);
        let _ = std::fs::remove_file(&file);
        read
    }

    fn tempfile_with(bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("saint-read-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn a_document_or_archive_is_not_read_as_text() {
        let refused = |bytes: &[u8]| {
            let error = read_scratch(bytes, READ_FILE_MAX_BYTES).unwrap_err();
            error.to_string()
        };
        assert_eq!(refused(b"PK\x03\x04\x14\x00\x06\x00word"), "File appears to be binary.");
        assert_eq!(
            refused(b"caf\xe9"),
            "File encoding is not supported for text editing."
        );
        let folder = read_text_file(&std::env::temp_dir(), READ_FILE_MAX_BYTES).unwrap_err();
        assert_eq!(folder.to_string(), "Path is not a file.");
    }

    #[test]
    fn a_long_file_is_cut_and_cannot_be_saved_back() {
        let cut = read_scratch(b"one\ntwo\n", 4).unwrap();
        assert_eq!(cut["contents"], json!("one\n"));
        assert_eq!(cut["truncated"], json!(true));
        assert_eq!(cut["version"], Value::Null);
        assert_eq!(cut["lineEnding"], Value::Null);
        let whole = read_scratch(b"one\ntwo\n", 8).unwrap();
        assert_eq!(whole["truncated"], json!(false));
        assert!(whole["version"].as_str().unwrap().starts_with("sha256:"));
    }

    #[test]
    fn a_file_of_any_size_and_kind_is_read_part_by_part() {
        let parts = |bytes: &[u8]| {
            let file = tempfile_with(bytes);
            let first = read_file_part(&file, 0).unwrap();
            let count = first["part"]["count"].as_u64().unwrap();
            let rest = (1..count).map(|index| read_file_part(&file, index).unwrap());
            let all: Vec<Value> = std::iter::once(first).chain(rest).collect();
            // Past the end is the last part: the file may have become shorter.
            assert_eq!(read_file_part(&file, count + 5).unwrap(), all[all.len() - 1]);
            std::fs::remove_file(&file).unwrap();
            all
        };
        let joined = |parts: &[Value]| {
            parts.iter().map(|part| part["contents"].as_str().unwrap()).collect::<String>()
        };
        // Three-byte characters do not line up with the parts.
        let long = "ế".repeat(700_000);
        let text = parts(long.as_bytes());
        assert_eq!(text.len(), 3);
        assert_eq!(joined(&text), long);
        assert_eq!(text[2]["part"], json!({ "index": 2, "count": 3, "size": 2_100_000, "binary": false }));
        assert_eq!(text[0]["version"], Value::Null);
        assert_eq!(joined(&parts(b"")), "");
        assert_eq!(joined(&parts(b"caf\xe9 au lait")), "caf\u{fffd} au lait");
        assert_eq!(joined(&parts(b"\xff\xfeh\0i\0")), "hi");
        let binary = parts(&[b"PK\x03\0".as_slice(), &vec![b'a'; 70_000]].concat());
        assert_eq!(binary.len(), 2);
        assert_eq!(binary[0]["part"]["binary"], json!(true));
        let line = "00000000  50 4b 03 00 61 61 61 61 61 61 61 61 61 61 61 61  PK..aaaaaaaaaaaa\n";
        assert!(binary[0]["contents"].as_str().unwrap().starts_with(line));
        assert!(binary[1]["contents"].as_str().unwrap().starts_with("00010000  61"));
    }

    #[test]
    fn a_text_file_keeps_its_encoding_and_line_endings() {
        let ending = |bytes: &[u8]| {
            read_scratch(bytes, READ_FILE_MAX_BYTES).unwrap()["lineEnding"].clone()
        };
        assert_eq!(ending(b""), json!("lf"));
        assert_eq!(ending(b"a\nb"), json!("lf"));
        assert_eq!(ending(b"a\r\nb\r\n"), json!("crlf"));
        assert_eq!(ending(b"a\rb"), json!("cr"));
        assert_eq!(ending(b"a\r\nb\n"), json!("mixed"));
        assert_eq!(ending(b"a\rb\n"), json!("mixed"));
        let marked = read_scratch(b"\xef\xbb\xbfa", READ_FILE_MAX_BYTES).unwrap();
        assert_eq!(marked["encoding"], json!("utf8-bom"));
        assert_eq!(marked["contents"], json!("a"));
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
