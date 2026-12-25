//! Native project import: `orchestration.listProjectImports`, `orchestration.importProject`
//! and `orchestration.loadProjectImportHistory`.
//!
//! Discovers local Codex and Claude conversations, groups them by workspace identity, copies a
//! selected conversation into an independent provider-native continuation bound to a new Saint
//! thread, and pages its older history on demand. Mirrors the TypeScript server's
//! `projectImport*` modules; origins and history pages live in the shared
//! `project_import_origins` / `project_import_history` tables.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, BufRead, Read, Seek, SeekFrom, Write as _},
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{types::Value as SqlValue, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

use super::{
    orchestration::{
        dispatch_command_scoped, emit_domain_event, emit_shell_thread_upserted, opencode,
        resolve_configured_binary,
    },
    server_and_provider::load_settings,
};
use crate::{config::ServerConfig, provider_accounts::codex_home, rpc_ws::RpcError, AppState};

const CODEX: &str = "codex";
const CLAUDE: &str = "claudeAgent";
const OPENCODE: &str = "opencode";
const IMPORT_PROVIDERS: [&str; 2] = [CODEX, CLAUDE];
const CATALOG_TTL: Duration = Duration::from_secs(30 * 60);
const IMPORT_RUNTIME_MODE: &str = "approval-required";
const HISTORY_PAGE_MESSAGES: usize = 20;
const HISTORY_PAGE_BYTES: usize = 1024 * 1024;
const HISTORY_APPLY_BATCH: usize = 20;
const CODEX_HISTORY_PAGE_TURNS: usize = 10;
const MAX_METADATA_BYTES: u64 = 32 * 1024 * 1024;
const MAX_METADATA_LINE_BYTES: usize = 8 * 1024 * 1024;
const METADATA_TAIL_BYTES: u64 = 64 * 1024;
const CODEX_RPC_TIMEOUT: Duration = Duration::from_secs(90);

fn import_error(message: impl Into<String>) -> RpcError {
    RpcError::new(message)
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn iso_from_millis(ms: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|d| d.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn parse_iso_millis(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value.trim())
        .ok()
        .map(|d| d.timestamp_millis())
}

fn system_time_iso(time: SystemTime) -> Option<String> {
    let ms = match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).ok()?,
        Err(e) => -i64::try_from(e.duration().as_millis()).ok()?,
    };
    iso_from_millis(ms)
}

// ---------------------------------------------------------------------------
// Paths and identity (TypeScript `projectImportPaths.ts`, `threadWorkspace.ts`)
// ---------------------------------------------------------------------------

/// `sha256(JSON.stringify(parts))`, the stable key the web client round-trips.
pub(crate) fn project_import_key(parts: &[&str]) -> String {
    let encoded = serde_json::to_string(parts).unwrap_or_default();
    hex::encode(Sha256::digest(encoded.as_bytes()))
}

/// Codex on Windows can store extended-length paths; map them to their ordinary drive/UNC form.
fn normalize_windows_import_path(value: &str) -> String {
    let Some(rest) = value.strip_prefix(r"\\?\") else {
        return value.to_string();
    };
    if rest
        .get(..4)
        .is_some_and(|head| head.eq_ignore_ascii_case(r"UNC\"))
    {
        return format!(r"\\{}", &rest[4..]);
    }
    let bytes = rest.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        rest.to_string()
    } else {
        value.to_string()
    }
}

/// `normalizeWorkspaceRootForComparison` with an explicit platform.
fn path_identity_for(value: &str, windows: bool) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let forward = trimmed.replace('\\', "/");
    let bytes = forward.as_bytes();
    let is_drive_root = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && forward[2..].chars().all(|c| c == '/');
    let prefix = if forward.starts_with("//") {
        "//"
    } else if forward.starts_with('/') {
        "/"
    } else {
        ""
    };
    let mut body = String::with_capacity(forward.len());
    let mut previous_slash = false;
    for c in forward[prefix.len()..].chars() {
        if c == '/' {
            if !previous_slash {
                body.push(c);
            }
            previous_slash = true;
        } else {
            body.push(c);
            previous_slash = false;
        }
    }
    let mut out = if is_drive_root {
        format!("{}/", &forward[..2])
    } else {
        format!("{prefix}{}", body.trim_end_matches('/'))
    };
    if cfg!(target_os = "macos")
        && (out.starts_with("/private/var/") || out.starts_with("/private/tmp/"))
    {
        out = out["/private".len()..].to_string();
    }
    if windows {
        out = out.to_lowercase();
    }
    out
}

fn path_identity(value: &str) -> String {
    path_identity_for(value, cfg!(windows))
}

/// `isWorkspaceRootWithin(candidate, ancestor)`: segment-aware containment by identity.
fn is_within(candidate: &str, ancestor: &str) -> bool {
    let candidate = path_identity(candidate);
    let ancestor = path_identity(ancestor);
    if candidate.is_empty() || ancestor.is_empty() {
        return false;
    }
    if candidate == ancestor {
        return true;
    }
    let prefix = if ancestor.ends_with('/') {
        ancestor
    } else {
        format!("{ancestor}/")
    };
    candidate.starts_with(&prefix)
}

fn same_path(left: &str, right: &str) -> bool {
    path_identity(left) == path_identity(right)
}

fn is_absolute_directory(value: &str) -> bool {
    !value.trim().is_empty() && !value.contains('\0') && Path::new(value).is_absolute()
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `path.resolve`: absolute, with `.` and `..` removed lexically.
fn resolve_absolute(path: &Path) -> PathBuf {
    let mut out = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().unwrap_or_default()
    };
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn base_name(value: &str) -> String {
    Path::new(value)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn display_canonical(path: PathBuf) -> String {
    let s = path_string(&path);
    if cfg!(windows) {
        normalize_windows_import_path(&s)
    } else {
        s
    }
}

/// `canonicalImportPath`: the physical path, or the canonical parent plus the missing name.
fn canonical_import_path(value: &str) -> io::Result<String> {
    let value = if cfg!(windows) {
        normalize_windows_import_path(value)
    } else {
        value.to_string()
    };
    let absolute = resolve_absolute(Path::new(&value));
    match fs::canonicalize(&absolute) {
        Ok(physical) => Ok(display_canonical(physical)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let Some((parent, name)) = absolute.parent().zip(absolute.file_name()) else {
                return Ok(path_string(&absolute));
            };
            let parent = canonical_import_path(&path_string(parent))?;
            Ok(path_string(&Path::new(&parent).join(name)))
        }
        Err(error) => Err(error),
    }
}

fn import_directory_exists(value: &str) -> io::Result<bool> {
    match fs::metadata(value) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn is_not_a_directory(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(20)
    }
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(267)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = error;
        false
    }
}

/// Errors that make one native entry unavailable without hiding the rest of the catalog.
fn is_inaccessible(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::PermissionDenied || is_not_a_directory(error) {
        return true;
    }
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(21)
    }
    #[cfg(windows)]
    {
        matches!(error.raw_os_error(), Some(5 | 123))
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GitWorkspace {
    root: String,
    worktree: Option<String>,
}

/// `parseManagedWorktreeWorkspaceRoot`: the main checkout behind a linked worktree's `.git` file.
fn parse_worktree_root(pointer: &str, worktree: &Path) -> Option<String> {
    let first = pointer.lines().next().unwrap_or("").trim();
    if !first
        .get(..7)
        .is_some_and(|head| head.eq_ignore_ascii_case("gitdir:"))
    {
        return None;
    }
    let value = first[7..].trim();
    if value.is_empty() {
        return None;
    }
    let gitdir = Path::new(value);
    let resolved = if gitdir.is_absolute() {
        resolve_absolute(gitdir)
    } else {
        resolve_absolute(&worktree.join(gitdir))
    };
    let resolved = path_string(&resolved);
    let sep = std::path::MAIN_SEPARATOR;
    let marker = format!("{sep}.git{sep}worktrees{sep}");
    resolved.rfind(&marker).map(|i| resolved[..i].to_string())
}

/// Reads Git's local pointer only; never runs Git.
fn find_import_git_workspace(cwd: &str) -> io::Result<Option<GitWorkspace>> {
    let mut current = PathBuf::from(cwd);
    loop {
        let git_path = current.join(".git");
        match fs::metadata(&git_path) {
            Ok(meta) if meta.is_dir() => {
                return Ok(Some(GitWorkspace {
                    root: path_string(&current),
                    worktree: None,
                }));
            }
            Ok(meta) if meta.is_file() => {
                let pointer = if meta.len() <= 8192 {
                    String::from_utf8_lossy(&fs::read(&git_path)?).into_owned()
                } else {
                    String::new()
                };
                if let Some(root) = parse_worktree_root(&pointer, &current) {
                    return Ok(Some(GitWorkspace {
                        root: canonical_import_path(&root)?,
                        worktree: Some(path_string(&current)),
                    }));
                }
                return Ok(Some(GitWorkspace {
                    root: path_string(&current),
                    worktree: None,
                }));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound || is_not_a_directory(&e) => {}
            Err(e) => return Err(e),
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => return Ok(None),
        }
    }
}

/// The main-checkout equivalent of `cwd` inside a linked worktree.
fn worktree_origin(root: &str, worktree: &str, cwd: &str) -> String {
    match Path::new(cwd).strip_prefix(worktree) {
        Ok(relative) if relative.as_os_str().is_empty() => root.to_string(),
        Ok(relative) => path_string(&Path::new(root).join(relative)),
        Err(_) => root.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Catalog (TypeScript `projectImportCatalog.ts`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct NativeProject {
    id: String,
    title: String,
    roots: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NativeSession {
    id: String,
    title: String,
    cwd: String,
    project_id: Option<String>,
    created_at: String,
    updated_at: String,
    archived: bool,
}

#[derive(Clone, Debug, Default)]
struct NativeCatalog {
    source_home: String,
    projects: Vec<NativeProject>,
    sessions: Vec<NativeSession>,
}

struct CatalogSource {
    provider: &'static str,
    instance_id: Option<String>,
    catalog: NativeCatalog,
}

#[derive(Clone, Debug)]
struct ExistingProject {
    id: String,
    title: String,
    workspace_root: String,
    kind: String,
    deleted: bool,
}

#[derive(Clone, Debug)]
struct ResolvedSession {
    native: NativeSession,
    key: String,
    provider: &'static str,
    instance_id: Option<String>,
    source_home: String,
}

#[derive(Clone, Debug)]
struct ResolvedProject {
    key: String,
    title: String,
    workspace_root: String,
    directory_exists: bool,
    existing_project_id: Option<String>,
    providers: Vec<&'static str>,
    threads: Vec<ResolvedSession>,
}

#[derive(Clone, Debug)]
struct FsErr {
    inaccessible: bool,
    message: String,
}

impl From<io::Error> for FsErr {
    fn from(error: io::Error) -> Self {
        Self {
            inaccessible: is_inaccessible(&error),
            message: error.to_string(),
        }
    }
}

type FsResult<T> = Result<T, FsErr>;

/// A stale or inaccessible native path must not hide other entries; other failures stay visible.
fn available<T>(result: FsResult<T>) -> Result<Option<T>, String> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.inaccessible => Ok(None),
        Err(error) => Err(error.message),
    }
}

#[derive(Default)]
struct Lookups {
    canonical: HashMap<String, FsResult<String>>,
    git: HashMap<String, FsResult<Option<GitWorkspace>>>,
    dirs: HashMap<String, FsResult<bool>>,
    derived: HashMap<String, FsResult<String>>,
}

impl Lookups {
    fn canonical(&mut self, value: &str) -> FsResult<String> {
        self.canonical
            .entry(value.to_string())
            .or_insert_with(|| canonical_import_path(value).map_err(FsErr::from))
            .clone()
    }

    fn git(&mut self, value: &str) -> FsResult<Option<GitWorkspace>> {
        self.git
            .entry(value.to_string())
            .or_insert_with(|| find_import_git_workspace(value).map_err(FsErr::from))
            .clone()
    }

    fn directory_exists(&mut self, value: &str) -> FsResult<bool> {
        self.dirs
            .entry(value.to_string())
            .or_insert_with(|| import_directory_exists(value).map_err(FsErr::from))
            .clone()
    }
}

fn most_specific_root(roots: &[String], cwd: &str) -> Option<String> {
    let mut best: Option<(&String, usize)> = None;
    for root in roots {
        if !is_within(cwd, root) {
            continue;
        }
        let len = path_identity(root).len();
        if best.map_or(true, |(_, best_len)| len > best_len) {
            best = Some((root, len));
        }
    }
    best.map(|(root, _)| root.clone())
}

struct SourceProjectRoots {
    title: String,
    roots: Vec<String>,
    has_unavailable_root: bool,
}

struct CatalogBuilder {
    lookups: Lookups,
    existing_by_root: HashMap<String, ExistingProject>,
    declared_roots: HashMap<String, (String, String)>,
    inference_roots: Vec<String>,
    projects: Vec<ResolvedProject>,
    project_index: HashMap<String, usize>,
}

impl CatalogBuilder {
    fn derived_workspace(&mut self, cwd: &str) -> FsResult<String> {
        if let Some(cached) = self.lookups.derived.get(cwd) {
            return cached.clone();
        }
        let result = self.derive_workspace_uncached(cwd);
        self.lookups.derived.insert(cwd.to_string(), result.clone());
        result
    }

    fn derive_workspace_uncached(&mut self, cwd: &str) -> FsResult<String> {
        let git = self.lookups.git(cwd)?;
        let existing = most_specific_root(&self.inference_roots, cwd);
        let Some(git) = git else {
            return Ok(existing.unwrap_or_else(|| cwd.to_string()));
        };
        // Saved Saint and explicitly declared Codex subprojects both outrank Git's root.
        if let Some(existing) = existing {
            if is_within(&existing, git.worktree.as_deref().unwrap_or(&git.root)) {
                return Ok(existing);
            }
        }
        if let Some(worktree) = git.worktree.as_deref() {
            let original = worktree_origin(&git.root, worktree, cwd);
            if let Some(original_existing) = most_specific_root(&self.inference_roots, &original) {
                if is_within(&original_existing, &git.root) {
                    return Ok(original_existing);
                }
            }
        }
        self.lookups.canonical(&git.root)
    }

    fn ensure_project(
        &mut self,
        root: &str,
        title: &str,
        provider: &'static str,
    ) -> FsResult<usize> {
        let identity = path_identity(root);
        let index = match self.project_index.get(&identity) {
            Some(index) => *index,
            None => {
                let directory_exists = self.lookups.directory_exists(root)?;
                let existing = self.existing_by_root.get(&identity);
                let title = existing
                    .map(|p| p.title.clone())
                    .or_else(|| self.declared_roots.get(&identity).map(|d| d.1.clone()))
                    .unwrap_or_else(|| title.to_string());
                self.projects.push(ResolvedProject {
                    key: project_import_key(&["project", &identity]),
                    title,
                    workspace_root: root.to_string(),
                    directory_exists,
                    existing_project_id: existing.map(|p| p.id.clone()),
                    providers: Vec::new(),
                    threads: Vec::new(),
                });
                let index = self.projects.len() - 1;
                self.project_index.insert(identity, index);
                index
            }
        };
        if !self.projects[index].providers.contains(&provider) {
            self.projects[index].providers.push(provider);
        }
        Ok(index)
    }
}

fn locale_order(left: &str, right: &str) -> std::cmp::Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| left.cmp(right))
}

/// Merges native provider metadata by local workspace identity, retaining each thread's source cwd.
fn build_project_import_catalog(
    sources: &[CatalogSource],
    existing_projects: &[ExistingProject],
) -> Result<Vec<ResolvedProject>, String> {
    let mut builder = CatalogBuilder {
        lookups: Lookups::default(),
        existing_by_root: HashMap::new(),
        declared_roots: HashMap::new(),
        inference_roots: Vec::new(),
        projects: Vec::new(),
        project_index: HashMap::new(),
    };
    let mut existing_order = Vec::new();
    for project in existing_projects {
        if project.deleted
            || (!project.kind.is_empty() && project.kind != "project")
            || !is_absolute_directory(&project.workspace_root)
        {
            continue;
        }
        let Some(root) = available(builder.lookups.canonical(&project.workspace_root))? else {
            continue;
        };
        // Keep a deterministic destination even if an older database holds duplicate roots.
        let identity = path_identity(&root);
        builder.existing_by_root.entry(identity).or_insert_with(|| {
            existing_order.push(root.clone());
            ExistingProject {
                workspace_root: root,
                ..project.clone()
            }
        });
    }
    let mut declared_order = Vec::new();
    for source in sources {
        if source.provider != CODEX || !is_absolute_directory(&source.catalog.source_home) {
            continue;
        }
        for project in &source.catalog.projects {
            for value in &project.roots {
                if !is_absolute_directory(value) {
                    continue;
                }
                let Some(root) = available(builder.lookups.canonical(value))? else {
                    continue;
                };
                let identity = path_identity(&root);
                builder.declared_roots.entry(identity).or_insert_with(|| {
                    declared_order.push(root.clone());
                    (root, project.title.clone())
                });
            }
        }
    }
    builder.inference_roots = existing_order.into_iter().chain(declared_order).collect();

    let mut imported_session_keys = HashSet::new();
    for source in sources {
        let provider = source.provider;
        let catalog = &source.catalog;
        if !is_absolute_directory(&catalog.source_home) {
            continue;
        }
        let source_home = builder
            .lookups
            .canonical(&catalog.source_home)
            .map_err(|e| e.message)?;
        let mut source_projects: HashMap<String, SourceProjectRoots> = HashMap::new();
        for source_project in &catalog.projects {
            let mut roots: Vec<String> = Vec::new();
            let mut root_identities = HashSet::new();
            let mut has_unavailable_root = false;
            for source_root in &source_project.roots {
                if !is_absolute_directory(source_root) {
                    continue;
                }
                let Some(physical_root) = available(builder.lookups.canonical(source_root))? else {
                    has_unavailable_root = true;
                    continue;
                };
                // Claude has no native project IDs: its discovery groups are cwd hints.
                let root = if provider == CLAUDE {
                    available(builder.derived_workspace(&physical_root))?
                } else {
                    Some(physical_root)
                };
                let Some(root) = root else {
                    has_unavailable_root = true;
                    continue;
                };
                let title = if provider == CLAUDE {
                    let name = base_name(&root);
                    if name.is_empty() {
                        source_project.title.clone()
                    } else {
                        name
                    }
                } else {
                    source_project.title.clone()
                };
                if available(builder.ensure_project(&root, &title, provider))?.is_none() {
                    has_unavailable_root = true;
                    continue;
                }
                if root_identities.insert(path_identity(&root)) {
                    roots.push(root);
                }
            }
            source_projects.insert(
                source_project.id.clone(),
                SourceProjectRoots {
                    title: source_project.title.clone(),
                    roots,
                    has_unavailable_root,
                },
            );
        }

        for session in &catalog.sessions {
            if session.id.trim().is_empty() || !is_absolute_directory(&session.cwd) {
                continue;
            }
            let key = project_import_key(&[provider, &source_home, &session.id]);
            if imported_session_keys.contains(&key) {
                continue;
            }
            let Some(cwd) = available(builder.lookups.canonical(&session.cwd))? else {
                continue;
            };
            let source_project = if provider == CODEX {
                session
                    .project_id
                    .as_ref()
                    .and_then(|id| source_projects.get(id))
            } else {
                None
            };
            let mut root: Option<String> = None;
            if let Some(source_project) = source_project {
                if source_project.roots.len() == 1 && !source_project.has_unavailable_root {
                    // Explicit assignment survives even after a temporary worktree is deleted.
                    root = Some(source_project.roots[0].clone());
                } else if !source_project.roots.is_empty() {
                    root = most_specific_root(&source_project.roots, &cwd);
                    if root.is_none() {
                        let Some(git) = available(builder.lookups.git(&cwd))? else {
                            continue;
                        };
                        if let Some(git) = git {
                            if let Some(worktree) = git.worktree.as_deref() {
                                let original = worktree_origin(&git.root, worktree, &cwd);
                                root = most_specific_root(&source_project.roots, &original);
                            }
                        }
                    }
                }
            }
            let assigned = root.is_some();
            let root = match root {
                Some(root) => root,
                None => match available(builder.derived_workspace(&cwd))? {
                    Some(root) => root,
                    None => continue,
                },
            };
            let title = match source_project {
                Some(source_project) if assigned => source_project.title.clone(),
                _ => {
                    let name = base_name(&root);
                    if name.is_empty() {
                        root.clone()
                    } else {
                        name
                    }
                }
            };
            let Some(index) = available(builder.ensure_project(&root, &title, provider))? else {
                continue;
            };
            builder.projects[index].threads.push(ResolvedSession {
                native: session.clone(),
                key: key.clone(),
                provider,
                instance_id: source.instance_id.clone(),
                source_home: source_home.clone(),
            });
            imported_session_keys.insert(key);
        }
    }

    let mut projects = builder.projects;
    for project in &mut projects {
        project.providers.sort_unstable();
        project.threads.sort_by(|left, right| {
            right
                .native
                .updated_at
                .cmp(&left.native.updated_at)
                .then_with(|| left.key.cmp(&right.key))
        });
    }
    projects.sort_by(|left, right| {
        locale_order(&left.title, &right.title).then_with(|| left.key.cmp(&right.key))
    });
    Ok(projects)
}

// ---------------------------------------------------------------------------
// Codex discovery (TypeScript `codexProjectImport.ts`)
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum CodexDiscoveryError {
    Unsupported(String),
    Unreadable,
}

impl From<io::Error> for CodexDiscoveryError {
    fn from(_: io::Error) -> Self {
        Self::Unreadable
    }
}

impl From<rusqlite::Error> for CodexDiscoveryError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Unreadable
    }
}

impl CodexDiscoveryError {
    fn message(&self) -> String {
        match self {
            Self::Unsupported(message) => message.clone(),
            Self::Unreadable => "Could not read local Codex project metadata.".to_string(),
        }
    }
}

fn realpath_if_present(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Ok(physical) => Ok(PathBuf::from(display_canonical(physical))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(resolve_absolute(path)),
        Err(e) => Err(e),
    }
}

/// The provenance identity of a Codex home, following Saint's overlay links to the original.
fn resolve_codex_import_home(configured_home: &Path) -> io::Result<PathBuf> {
    let home = realpath_if_present(configured_home)?;
    match fs::canonicalize(home.join(".codex-global-state.json")) {
        Ok(state_file) => {
            let state_file = PathBuf::from(display_canonical(state_file));
            if let Some(state_home) = state_file.parent() {
                if state_home != home {
                    return Ok(state_home.to_path_buf());
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    // Windows overlays without file-symlink privilege link directories via junctions.
    let sessions = home.join("sessions");
    match fs::symlink_metadata(&sessions) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = PathBuf::from(display_canonical(fs::canonicalize(&sessions)?));
            if let Some(parent) = target.parent() {
                return Ok(parent.to_path_buf());
            }
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(home)
}

fn read_desktop_state(home: &Path) -> Result<Value, CodexDiscoveryError> {
    match fs::read_to_string(home.join(".codex-global-state.json")) {
        Ok(raw) => {
            let value: Value =
                serde_json::from_str(&raw).map_err(|_| CodexDiscoveryError::Unreadable)?;
            Ok(if value.is_object() { value } else { json!({}) })
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(json!({})),
        Err(_) => Err(CodexDiscoveryError::Unreadable),
    }
}

fn find_state_database(sqlite_home: &Path) -> io::Result<Option<PathBuf>> {
    let entries = match fs::read_dir(sqlite_home) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut best: Option<(u64, PathBuf)> = None;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(version) = name
            .strip_prefix("state_")
            .and_then(|rest| rest.strip_suffix(".sqlite"))
            .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|digits| digits.parse::<u64>().ok())
        else {
            continue;
        };
        if best.as_ref().map_or(true, |(v, _)| version > *v) {
            best = Some((version, sqlite_home.join(name)));
        }
    }
    Ok(best.map(|(_, path)| path))
}

type SqlRow = HashMap<String, SqlValue>;

fn sql_rows(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<SqlRow>> {
    let mut stmt = conn.prepare(sql)?;
    let names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let rows = stmt.query_map([], |row| {
        let mut map = HashMap::new();
        for (i, name) in names.iter().enumerate() {
            map.insert(name.clone(), row.get::<_, SqlValue>(i)?);
        }
        Ok(map)
    })?;
    rows.collect()
}

fn sql_text(row: &SqlRow, column: &str) -> Option<String> {
    match row.get(column) {
        Some(SqlValue::Text(s)) if !s.trim().is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn json_text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string)
}

fn require_columns(
    conn: &Connection,
    table: &str,
    required: &[&str],
) -> Result<HashSet<String>, CodexDiscoveryError> {
    let columns: HashSet<String> = sql_rows(conn, &format!("PRAGMA table_info({table})"))?
        .iter()
        .filter_map(|row| sql_text(row, "name"))
        .collect();
    if required.iter().any(|name| !columns.contains(*name)) {
        return Err(CodexDiscoveryError::Unsupported(format!(
            "Unsupported Codex {table} metadata schema."
        )));
    }
    Ok(columns)
}

fn read_codex_database_projects(
    conn: &Connection,
    tables: &HashSet<String>,
) -> Result<Vec<NativeProject>, CodexDiscoveryError> {
    if !tables.contains("projects") && !tables.contains("project_roots") {
        return Ok(Vec::new());
    }
    require_columns(conn, "projects", &["id", "name"])?;
    require_columns(conn, "project_roots", &["project_id", "path", "position"])?;
    let roots = sql_rows(
        conn,
        "SELECT project_id, path FROM project_roots ORDER BY position",
    )?;
    let projects = sql_rows(conn, "SELECT id, name FROM projects")?;
    Ok(projects
        .iter()
        .filter_map(|project| {
            let id = sql_text(project, "id")?;
            Some(NativeProject {
                title: sql_text(project, "name").unwrap_or_else(|| id.clone()),
                roots: roots
                    .iter()
                    .filter(|root| sql_text(root, "project_id").as_deref() == Some(id.as_str()))
                    .filter_map(|root| sql_text(root, "path"))
                    .collect(),
                id,
            })
        })
        .collect())
}

fn merge_legacy_codex_projects(
    modern: Vec<NativeProject>,
    state: &Value,
    homes: &[String],
) -> (Vec<NativeProject>, HashMap<String, String>) {
    let mut projects = modern;
    let mut legacy_ids = HashMap::new();
    let mappings = state
        .get("app-server-project-id-by-legacy-project-id-by-host")
        .filter(|v| v.is_object());
    let host_mappings: Vec<&Value> = homes
        .iter()
        .filter_map(|home| mappings.and_then(|m| m.get(format!("local:{home}"))))
        .collect();
    let Some(local) = state.get("local-projects").and_then(Value::as_object) else {
        return (projects, legacy_ids);
    };
    for (key, value) in local {
        let legacy_id = json_text(&value["id"]).unwrap_or_else(|| key.clone());
        let mapped = host_mappings
            .iter()
            .filter_map(|mapping| json_text(&mapping[&legacy_id]))
            .find(|id| projects.iter().any(|p| &p.id == id));
        let id = mapped.unwrap_or_else(|| legacy_id.clone());
        legacy_ids.insert(legacy_id, id.clone());
        if projects.iter().any(|p| p.id == id) {
            continue;
        }
        let roots: Vec<String> = value["rootPaths"]
            .as_array()
            .map(|roots| roots.iter().filter_map(json_text).collect())
            .unwrap_or_default();
        let title = json_text(&value["name"]).unwrap_or_else(|| {
            let name = base_name(roots.first().map(String::as_str).unwrap_or(&id));
            if name.is_empty() {
                id.clone()
            } else {
                name
            }
        });
        projects.push(NativeProject { id, title, roots });
    }
    (projects, legacy_ids)
}

fn is_internal_codex_thread(row: &SqlRow, children: &HashSet<String>) -> bool {
    let id = sql_text(row, "id").unwrap_or_default();
    if children.contains(&id) || sql_text(row, "parent_thread_id").is_some() {
        return true;
    }
    let source = sql_text(row, "source").unwrap_or_default();
    let thread_source = sql_text(row, "thread_source")
        .unwrap_or_default()
        .to_lowercase();
    let lower_source = source.to_lowercase();
    if lower_source.starts_with("subagent")
        || lower_source.starts_with("sub_agent")
        || thread_source.starts_with("subagent")
        || thread_source.starts_with("sub_agent")
        || thread_source.starts_with("guardian")
    {
        return true;
    }
    if !source.starts_with('{') {
        return false;
    }
    serde_json::from_str::<Value>(&source)
        .ok()
        .and_then(|v| v.as_object().map(|o| o.contains_key("subagent")))
        .unwrap_or(false)
}

fn codex_timestamp(
    milliseconds: Option<&SqlValue>,
    seconds: Option<&SqlValue>,
) -> Result<String, CodexDiscoveryError> {
    let number = |value: Option<&SqlValue>| match value {
        Some(SqlValue::Integer(i)) => Some(*i as f64),
        Some(SqlValue::Real(f)) => Some(*f),
        _ => None,
    };
    let ms = number(milliseconds).or_else(|| number(seconds).map(|s| s * 1000.0));
    ms.filter(|ms| ms.is_finite())
        .and_then(|ms| iso_from_millis(ms.trunc() as i64))
        .ok_or_else(|| {
            CodexDiscoveryError::Unsupported(
                "Codex thread metadata has an unsupported timestamp.".to_string(),
            )
        })
}

fn read_codex_database_sessions(
    conn: &Connection,
    tables: &HashSet<String>,
    state: &Value,
    legacy_ids: &HashMap<String, String>,
    projects: &[NativeProject],
) -> Result<Vec<NativeSession>, CodexDiscoveryError> {
    let columns = require_columns(
        conn,
        "threads",
        &["id", "cwd", "source", "created_at", "updated_at"],
    )?;
    let selected: Vec<&str> = [
        "id",
        "cwd",
        "source",
        "created_at",
        "updated_at",
        "created_at_ms",
        "updated_at_ms",
        "name",
        "title",
        "project_id",
        "archived",
        "thread_source",
        "parent_thread_id",
    ]
    .into_iter()
    .filter(|column| columns.contains(*column))
    .collect();
    let children: HashSet<String> = if tables.contains("thread_spawn_edges") {
        sql_rows(conn, "SELECT child_thread_id FROM thread_spawn_edges")?
            .iter()
            .filter_map(|row| sql_text(row, "child_thread_id"))
            .collect()
    } else {
        HashSet::new()
    };
    let project_ids: HashSet<&str> = projects.iter().map(|p| p.id.as_str()).collect();
    let assignments = state
        .get("thread-project-assignments")
        .filter(|v| v.is_object());
    let projectless: HashSet<&str> = state["projectless-thread-ids"]
        .as_array()
        .map(|ids| ids.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut sessions = Vec::new();
    for row in sql_rows(
        conn,
        &format!("SELECT {} FROM threads", selected.join(", ")),
    )? {
        let (Some(id), Some(cwd)) = (sql_text(&row, "id"), sql_text(&row, "cwd")) else {
            continue;
        };
        if is_internal_codex_thread(&row, &children) {
            continue;
        }
        let assignment = assignments.and_then(|a| a.get(&id));
        let legacy_id = assignment
            .filter(|a| !projectless.contains(id.as_str()) && a["projectKind"] == "local")
            .and_then(|a| json_text(&a["projectId"]));
        let candidate = sql_text(&row, "project_id")
            .or_else(|| legacy_id.and_then(|legacy| legacy_ids.get(&legacy).cloned()));
        sessions.push(NativeSession {
            title: sql_text(&row, "name")
                .or_else(|| sql_text(&row, "title"))
                .unwrap_or_else(|| id.clone()),
            cwd,
            project_id: candidate.filter(|c| project_ids.contains(c.as_str())),
            created_at: codex_timestamp(row.get("created_at_ms"), row.get("created_at"))?,
            updated_at: codex_timestamp(row.get("updated_at_ms"), row.get("updated_at"))?,
            archived: matches!(row.get("archived"), Some(SqlValue::Integer(1))),
            id,
        });
    }
    Ok(sessions)
}

fn discover_codex_projects(
    configured_home: &Path,
    sqlite_home: Option<&str>,
) -> Result<NativeCatalog, String> {
    discover_codex_projects_inner(configured_home, sqlite_home).map_err(|e| e.message())
}

fn discover_codex_projects_inner(
    configured_home: &Path,
    sqlite_home: Option<&str>,
) -> Result<NativeCatalog, CodexDiscoveryError> {
    let configured = resolve_absolute(configured_home);
    let home = realpath_if_present(&configured)?;
    let source_home = resolve_codex_import_home(&configured)?;
    let state = read_desktop_state(&home)?;
    let sqlite_home = realpath_if_present(
        &sqlite_home
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| source_home.clone()),
    )?;
    let homes = [
        path_string(&source_home),
        path_string(&home),
        path_string(&configured),
        path_string(&sqlite_home),
    ];
    let Some(db_path) = find_state_database(&sqlite_home)? else {
        let (projects, _) = merge_legacy_codex_projects(Vec::new(), &state, &homes);
        return Ok(NativeCatalog {
            source_home: path_string(&source_home),
            projects,
            sessions: Vec::new(),
        });
    };
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // One read transaction keeps projects, assignments and threads on one snapshot.
    conn.execute_batch("BEGIN")?;
    let result = (|| {
        let tables: HashSet<String> =
            sql_rows(&conn, "SELECT name FROM sqlite_master WHERE type = 'table'")?
                .iter()
                .filter_map(|row| sql_text(row, "name"))
                .collect();
        let modern = read_codex_database_projects(&conn, &tables)?;
        let (projects, legacy_ids) = merge_legacy_codex_projects(modern, &state, &homes);
        let sessions =
            read_codex_database_sessions(&conn, &tables, &state, &legacy_ids, &projects)?;
        Ok(NativeCatalog {
            source_home: path_string(&source_home),
            projects,
            sessions,
        })
    })();
    let _ = conn.execute_batch("ROLLBACK");
    result
}

// ---------------------------------------------------------------------------
// Claude discovery (TypeScript `claudeProjectImport.ts` + Claude Agent SDK `listSessions`)
// ---------------------------------------------------------------------------

fn is_claude_session_file_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".jsonl") else {
        return false;
    };
    stem.len() == 36
        && stem.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Top-level session transcripts by id; the newest file wins. Never recurses into subagents.
fn claude_session_files(config_dir: &Path) -> io::Result<HashMap<String, PathBuf>> {
    let projects_dir = config_dir.join("projects");
    let mut files: HashMap<String, (PathBuf, SystemTime)> = HashMap::new();
    let entries = match fs::read_dir(&projects_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => return Err(e),
    };
    for project in entries {
        let project = project?;
        if !project.file_type()?.is_dir() {
            continue;
        }
        let inner = match fs::read_dir(project.path()) {
            Ok(inner) => inner,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for file in inner {
            let file = file?;
            let name = file.file_name().to_string_lossy().into_owned();
            if !file.file_type()?.is_file() || !is_claude_session_file_name(&name) {
                continue;
            }
            let id = name[..name.len() - 6].to_string();
            let modified = file
                .metadata()?
                .modified()
                .unwrap_or(SystemTime::UNIX_EPOCH);
            if files
                .get(&id)
                .is_some_and(|(_, previous)| *previous >= modified)
            {
                continue;
            }
            files.insert(id, (file.path(), modified));
        }
    }
    Ok(files
        .into_iter()
        .map(|(id, (path, _))| (id, path))
        .collect())
}

/// Calls `visit` for each JSON object line, skipping oversized or malformed records.
fn for_each_transcript_entry(
    reader: impl BufRead,
    mut visit: impl FnMut(&str, &serde_json::Map<String, Value>) -> bool,
) -> io::Result<()> {
    let mut reader = reader;
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        if reader.read_until(b'\n', &mut buffer)? == 0 {
            return Ok(());
        }
        if buffer.len() > MAX_METADATA_LINE_BYTES {
            continue;
        }
        let line = String::from_utf8_lossy(&buffer);
        let line = line.trim_end_matches(['\n', '\r']);
        let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if !visit(line, &entry) {
            return Ok(());
        }
    }
}

#[derive(Default)]
struct FirstPromptState {
    command_fallback: String,
}

/// The SDK's first-prompt summary rules for one user entry.
fn first_prompt_of(
    entry: &serde_json::Map<String, Value>,
    state: &mut FirstPromptState,
) -> Option<String> {
    if entry.get("type").and_then(Value::as_str) != Some("user")
        || entry.get("isMeta") == Some(&Value::Bool(true))
        || entry.get("isCompactSummary") == Some(&Value::Bool(true))
    {
        return None;
    }
    let content = entry.get("message")?.get("content")?;
    let mut texts: Vec<&str> = Vec::new();
    match content {
        Value::String(s) => texts.push(s),
        Value::Array(parts) => {
            for part in parts {
                match part.get("type").and_then(Value::as_str) {
                    Some("tool_result") => return None,
                    Some("text") => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            texts.push(text);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    for text in texts {
        let text = text.replace('\n', " ");
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        if let Some(start) = text.find("<command-name>") {
            let rest = &text[start + "<command-name>".len()..];
            if let Some(end) = rest.find("</command-name>") {
                if state.command_fallback.is_empty() {
                    state.command_fallback = rest[..end].to_string();
                }
                continue;
            }
        }
        if let Some(start) = text.find("<bash-input>") {
            let rest = &text[start + "<bash-input>".len()..];
            if let Some(end) = rest.find("</bash-input>") {
                return Some(format!("! {}", rest[..end].trim()));
            }
        }
        if is_markup_or_interruption(text) {
            continue;
        }
        if text.chars().count() > 200 {
            let truncated: String = text.chars().take(200).collect();
            return Some(format!("{}\u{2026}", truncated.trim()));
        }
        return Some(text.to_string());
    }
    None
}

/// `^(?:\s*<[a-z][\w-]*[\s>]|\[Request interrupted by user[^\]]*\])`
fn is_markup_or_interruption(text: &str) -> bool {
    let trimmed = text.trim_start();
    let mut chars = trimmed.chars();
    if chars.next() == Some('<') && chars.next().is_some_and(|c| c.is_ascii_lowercase()) {
        for c in chars {
            if c.is_whitespace() || c == '>' {
                return true;
            }
            if !(c.is_alphanumeric() || c == '_' || c == '-') {
                return false;
            }
        }
        return false;
    }
    text.strip_prefix("[Request interrupted by user")
        .is_some_and(|rest| rest.contains(']'))
}

#[derive(Default)]
struct ClaudeTranscriptSummary {
    sidechain: bool,
    custom_title: Option<String>,
    ai_title: Option<String>,
    last_prompt: Option<String>,
    summary: Option<String>,
    first_prompt: Option<String>,
    media_fallback: Option<&'static str>,
    first_timestamp: Option<String>,
    first_cwd: Option<String>,
    relocated_cwd: Option<String>,
}

impl ClaudeTranscriptSummary {
    fn visit_tail_fields(&mut self, session_id: &str, entry: &serde_json::Map<String, Value>) {
        let text = |key: &str| entry.get(key).and_then(json_text);
        if let Some(v) = text("customTitle") {
            self.custom_title = Some(v);
        }
        if let Some(v) = text("aiTitle") {
            self.ai_title = Some(v);
        }
        if let Some(v) = text("lastPrompt") {
            self.last_prompt = Some(v);
        }
        if let Some(v) = text("summary") {
            self.summary = Some(v);
        }
        if entry.get("type").and_then(Value::as_str) == Some("relocated")
            && entry.get("sessionId").and_then(Value::as_str) == Some(session_id)
        {
            if let Some(cwd) = entry
                .get("relocatedCwd")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                self.relocated_cwd = Some(cwd.to_string());
            }
        }
    }
}

fn absolute_cwd(value: Option<&Value>) -> Option<String> {
    let cwd = value?.as_str()?;
    Path::new(cwd)
        .is_absolute()
        .then(|| path_string(&resolve_absolute(Path::new(cwd))))
}

fn summarize_claude_transcript(
    path: &Path,
    session_id: &str,
) -> io::Result<ClaudeTranscriptSummary> {
    let mut summary = ClaudeTranscriptSummary::default();
    let file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut first_line = true;
    let mut prompt_state = FirstPromptState::default();
    for_each_transcript_entry(
        io::BufReader::new(file.take(MAX_METADATA_BYTES)),
        |line, entry| {
            if first_line {
                first_line = false;
                if entry.get("isSidechain") == Some(&Value::Bool(true)) {
                    summary.sidechain = true;
                    return false;
                }
            }
            summary.visit_tail_fields(session_id, entry);
            if summary.first_timestamp.is_none() {
                summary.first_timestamp = entry
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .and_then(parse_iso_millis)
                    .and_then(iso_from_millis);
            }
            if entry.get("isSidechain") != Some(&Value::Bool(true)) && summary.first_cwd.is_none() {
                summary.first_cwd = absolute_cwd(entry.get("cwd"));
            }
            if summary.first_prompt.is_none() {
                summary.first_prompt = first_prompt_of(entry, &mut prompt_state);
            }
            if summary.media_fallback.is_none()
                && entry.get("type").and_then(Value::as_str) == Some("user")
                && !line.contains("\"tool_result\"")
                && entry.get("isMeta") != Some(&Value::Bool(true))
            {
                if line.contains("\"type\":\"image\"") {
                    summary.media_fallback = Some("Image");
                } else if line.contains("\"type\":\"document\"") {
                    summary.media_fallback = Some("Document");
                }
            }
            true
        },
    )?;
    if summary.first_prompt.is_none() && !prompt_state.command_fallback.is_empty() {
        summary.first_prompt = Some(prompt_state.command_fallback);
    }
    if !summary.sidechain && size > MAX_METADATA_BYTES {
        // Titles and relocations are appended; read the tail of very large transcripts too.
        let mut file = fs::File::open(path)?;
        file.seek(SeekFrom::Start(size.saturating_sub(METADATA_TAIL_BYTES)))?;
        let mut reader = io::BufReader::new(file);
        let mut skipped = Vec::new();
        reader.read_until(b'\n', &mut skipped)?;
        for_each_transcript_entry(reader, |_, entry| {
            summary.visit_tail_fields(session_id, entry);
            true
        })?;
    }
    Ok(summary)
}

fn discover_claude_projects(config_dir: &Path) -> Result<NativeCatalog, String> {
    let source_home = resolve_absolute(config_dir);
    let files = claude_session_files(&source_home).map_err(|e| e.to_string())?;
    let mut sessions = Vec::new();
    let mut projects: HashMap<String, NativeProject> = HashMap::new();
    for (id, path) in files {
        let summary = match summarize_claude_transcript(&path, &id) {
            Ok(summary) => summary,
            // A source can disappear while the user is choosing projects.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.to_string()),
        };
        if summary.sidechain {
            continue;
        }
        let Some(cwd) = summary
            .relocated_cwd
            .as_deref()
            .and_then(|c| absolute_cwd(Some(&Value::String(c.to_string()))))
            .or(summary.first_cwd.clone())
        else {
            continue;
        };
        let custom_title = summary.custom_title.clone();
        let Some(listed) = custom_title
            .clone()
            .or(summary.ai_title)
            .or(summary.last_prompt)
            .or(summary.summary)
            .or(summary.first_prompt)
            .or(summary.media_fallback.map(ToString::to_string))
        else {
            continue;
        };
        let Some(updated_at) = fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(system_time_iso)
        else {
            continue;
        };
        let created_at = summary
            .first_timestamp
            .unwrap_or_else(|| updated_at.clone());
        let title = custom_title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .or_else(|| Some(listed.trim().to_string()).filter(|t| !t.is_empty()))
            .unwrap_or_else(|| base_name(&cwd));
        let project_title = {
            let name = base_name(&cwd);
            if name.is_empty() {
                cwd.clone()
            } else {
                name
            }
        };
        projects
            .entry(cwd.clone())
            .or_insert_with(|| NativeProject {
                id: cwd.clone(),
                title: project_title,
                roots: vec![cwd.clone()],
            });
        sessions.push(NativeSession {
            id,
            title,
            project_id: Some(cwd.clone()),
            cwd,
            created_at,
            updated_at,
            archived: false,
        });
    }
    sessions.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut projects: Vec<NativeProject> = projects.into_values().collect();
    projects.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(NativeCatalog {
        source_home: path_string(&source_home),
        projects,
        sessions,
    })
}

// ---------------------------------------------------------------------------
// Accounts (TypeScript `projectImportSources.ts`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ImportSource {
    provider: &'static str,
    instance_id: String,
    is_default: bool,
    account_label: Option<String>,
    /// Codex home or Claude config directory that this account's history lives in.
    home: Result<PathBuf, String>,
    /// `CODEX_HOME` the runtime launches this account with, when it sets one.
    codex_home_env: Option<PathBuf>,
    codex_sqlite_home: Option<String>,
}

fn provider_display_name(provider: &str) -> &'static str {
    match provider {
        CODEX => "Codex",
        OPENCODE => "OpenCode",
        _ => "Claude",
    }
}

fn instance_display_name(instance_id: &str, raw: &Value) -> String {
    if let Some(name) = raw["displayName"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return name.to_string();
    }
    let mut spaced = String::new();
    let mut previous: Option<char> = None;
    for c in instance_id.chars() {
        if c == '_' || c == '-' {
            if !spaced.ends_with(' ') {
                spaced.push(' ');
            }
        } else {
            if c.is_ascii_uppercase() && previous.is_some_and(|p| p.is_ascii_lowercase()) {
                spaced.push(' ');
            }
            spaced.push(c);
        }
        previous = Some(c);
    }
    let mut out = String::new();
    let mut at_word_start = true;
    for c in spaced.chars() {
        if at_word_start && c.is_alphanumeric() {
            out.extend(c.to_uppercase());
        } else {
            out.push(c);
        }
        at_word_start = !(c.is_alphanumeric() || c == '_');
    }
    out
}

/// The Claude config dir the runtime launches `instance_id` with (`CLAUDE_CONFIG_DIR`).
fn claude_config_dir(config: &ServerConfig, settings: &Value, instance_id: &str) -> PathBuf {
    let configured = crate::provider_accounts::claude_config_dir(config, settings, instance_id);
    if let Some(dir) = configured {
        return resolve_absolute(&dir);
    }
    match std::env::var("CLAUDE_CONFIG_DIR") {
        Ok(dir) if !dir.trim().is_empty() => resolve_absolute(Path::new(dir.trim())),
        _ => config.home_dir.join(".claude"),
    }
}

fn codex_import_home(
    config: &ServerConfig,
    settings: &Value,
    instance_id: &str,
) -> (Result<PathBuf, String>, Option<PathBuf>) {
    match codex_home(config, settings, instance_id) {
        Ok(Some(home)) => (Ok(resolve_absolute(&home)), Some(home)),
        Ok(None) => {
            let home = match std::env::var("CODEX_HOME") {
                Ok(dir) if !dir.trim().is_empty() => resolve_absolute(Path::new(dir.trim())),
                _ => config.home_dir.join(".codex"),
            };
            (Ok(home), None)
        }
        Err(message) => (Err(message), None),
    }
}

/// Every Codex/Claude account to scan: defaults first, then enabled non-default accounts.
fn resolve_import_sources(
    settings: &Value,
    providers: &[&'static str],
    config: &ServerConfig,
) -> Vec<ImportSource> {
    struct Instance {
        id: String,
        raw: Value,
        enabled: bool,
    }
    let mut out = Vec::new();
    for provider in providers {
        let legacy = &settings["providers"][*provider];
        let mut instances: Vec<Instance> = vec![Instance {
            id: (*provider).to_string(),
            raw: Value::Null,
            enabled: legacy["enabled"] != false,
        }];
        if *provider == CODEX {
            for account in legacy["accounts"].as_array().into_iter().flatten() {
                let account_id = account["id"].as_str().map(str::trim).unwrap_or("");
                // Only ids the runtime can route (`codex_<accountId>`) are scannable.
                if account_id.is_empty()
                    || account_id == "default"
                    || !account_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                {
                    continue;
                }
                let label = account["label"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(account_id);
                instances.push(Instance {
                    id: format!("codex_{account_id}"),
                    raw: json!({ "displayName": label }),
                    enabled: legacy["enabled"] != false,
                });
            }
        }
        if let Some(explicit) = settings["providerInstances"].as_object() {
            let mut ids: Vec<&String> = explicit.keys().collect();
            ids.sort();
            for id in ids {
                let raw = &explicit[id.as_str()];
                if raw["driver"].as_str() != Some(provider) {
                    continue;
                }
                let enabled = raw["enabled"] != false && raw["config"]["enabled"] != false;
                if let Some(existing) = instances.iter_mut().find(|i| &i.id == id) {
                    let display = if raw["displayName"].is_string() {
                        raw["displayName"].clone()
                    } else {
                        existing.raw["displayName"].clone()
                    };
                    existing.raw = json!({ "displayName": display });
                    existing.enabled = enabled;
                } else {
                    instances.push(Instance {
                        id: id.clone(),
                        raw: raw.clone(),
                        enabled,
                    });
                }
            }
        }
        for instance in instances {
            let is_default = instance.id == *provider;
            if !instance.enabled && !is_default {
                continue;
            }
            let account_label =
                (!is_default).then(|| instance_display_name(&instance.id, &instance.raw));
            let (home, codex_home_env, codex_sqlite_home) = if *provider == CODEX {
                let (home, env) = codex_import_home(config, settings, &instance.id);
                let sqlite = crate::provider_accounts::environment_value(
                    config,
                    settings,
                    &instance.id,
                    "CODEX_SQLITE_HOME",
                )
                .or_else(|| std::env::var("CODEX_SQLITE_HOME").ok())
                .filter(|s| !s.trim().is_empty());
                (home, env, sqlite)
            } else {
                (
                    Ok(claude_config_dir(config, settings, &instance.id)),
                    None,
                    None,
                )
            };
            out.push(ImportSource {
                provider,
                instance_id: instance.id,
                is_default,
                account_label,
                home,
                codex_home_env,
                codex_sqlite_home,
            });
        }
    }
    out
}

#[tokio::test]
async fn imports_claude_session_once_and_preserves_source() {
    // Claude names a project's folder after its real path; Windows may shorten the temp folder's.
    let root = fs::canonicalize(std::env::temp_dir()).unwrap();
    let root = saint_providers::skills_catalog::display_path(root)
        .join(format!("saint-import-{}", uuid::Uuid::new_v4()));
    let work = root.join("workspace");
    let home = root.join("claude");
    let project_dir = home
        .join("projects")
        .join(claude_project_dir_name(&work.to_string_lossy()));
    fs::create_dir_all(&project_dir).unwrap();
    fs::create_dir_all(&work).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let file = project_dir.join(format!("{id}.jsonl"));
    let parent = Uuid::new_v4().to_string();
    let user = json!({
        "type":"user","sessionId":id,"uuid":parent,
        "timestamp":"2026-01-02T00:00:00Z","cwd":work,
        "message":{"role":"user","content":"Import this message"}
    })
    .to_string();
    fs::write(&file, &user).unwrap();
    assert!(fork_claude_session(&home, &id, None).is_err());
    let mut assistant = json!({
        "type":"assistant","sessionId":id,"uuid":Uuid::new_v4().to_string(),"parentUuid":parent,
        "timestamp":"2026-01-02T00:00:01Z","cwd":work,
        "message":{"role":"assistant","content":[{"type":"text","text":"Reply"}],"stop_reason":null}
    });
    fs::write(&file, format!("{user}\n{assistant}\n")).unwrap();
    assert!(fork_claude_session(&home, &id, None).is_err());
    assistant["message"]["stop_reason"] = json!("max_tokens");
    assistant["message"]["content"][0]["type"] = json!("tool_use");
    fs::write(&file, format!("{user}\n{assistant}\n")).unwrap();
    assert!(fork_claude_session(&home, &id, None).is_err());
    assistant["message"]["content"][0]["type"] = json!("text");
    let original = format!("{user}\n{assistant}\n");
    fs::write(&file, &original).unwrap();
    let mut state = AppState::with_db(None, Some(root.join("test.sqlite")));
    let config = Arc::make_mut(&mut state.config);
    config.home_dir = root.clone();
    config.settings_path = root.join("settings.json");
    fs::write(
        &config.settings_path,
        json!({"providers":{"claudeAgent":{"homePath":home}}}).to_string(),
    )
    .unwrap();
    let state = Arc::new(state);
    let preview = list_project_imports(state.clone(), json!({"providers":[CLAUDE]}), None)
        .await
        .unwrap();
    let project = &preview["projects"][0];
    let request = json!({"projectKey":project["key"],"threadKey":project["threads"][0]["key"]});
    assert!(request["threadKey"].is_string(), "{preview}");
    let first = import_project(state.clone(), request.clone(), None)
        .await
        .unwrap();
    assert_eq!(first["status"], "imported");
    let thread = first["threadId"].as_str().unwrap();
    assert!(!is_import_pending(&state, thread).unwrap());
    let repeat = import_project(state.clone(), request, None).await.unwrap();
    assert_eq!(repeat["threadId"], thread);
    let messages = state
        .db
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .list_thread_messages_json(thread)
        .unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["text"], "Import this message");
    let target = Uuid::new_v4().to_string();
    dispatch_command_scoped(state.clone(), json!({
        "type":"thread.create","commandId":Uuid::new_v4().to_string(),"projectId":first["projectId"],
        "threadId":target,"title":"Import by ID","runtimeMode":"auto",
        "modelSelection":{"provider":CLAUDE,"model":"default"},"createdAt":now_iso()
    }), None).await.unwrap();
    assert!(
        import_thread(&state, &json!({"threadId":target,"externalId":"../bad"}))
            .await
            .is_err()
    );
    assert!(read_binding(&state, &target).unwrap().is_none());
    let direct = json!({"threadId":target,"externalId":id});
    import_thread(&state, &direct).await.unwrap();
    import_thread(&state, &direct).await.unwrap();
    assert_eq!(
        read_binding(&state, &target).unwrap().unwrap().cursor["resume"],
        id
    );
    let db = state.db.as_ref().unwrap().lock().unwrap();
    assert_eq!(db.list_thread_messages_json(&target).unwrap().len(), 2);
    assert_eq!(
        db.get_thread_session_json(&target).unwrap().unwrap()["runtimeMode"],
        "auto"
    );
    drop(db);
    assert_eq!(fs::read_to_string(file).unwrap(), original);
    drop(state);
    let _ = fs::remove_dir_all(root);
}

/// The storage identity a source was discovered from; import revalidates it.
fn resolve_source_home(source: &ImportSource) -> Result<String, String> {
    let home = source.home.clone()?;
    if source.provider == CODEX {
        resolve_codex_import_home(&home)
            .map(|p| path_string(&p))
            .map_err(|e| e.to_string())
    } else {
        canonical_import_path(&path_string(&home)).map_err(|e| e.to_string())
    }
}

fn discover_source(source: &ImportSource) -> Result<NativeCatalog, String> {
    let home = source.home.clone()?;
    if source.provider == CODEX {
        discover_codex_projects(&home, source.codex_sqlite_home.as_deref())
    } else {
        discover_claude_projects(&home)
    }
}

fn ensure_provider_enabled(settings: &Value, provider: &str) -> Result<(), RpcError> {
    if settings["providers"][provider]["enabled"] == false {
        return Err(import_error(format!(
            "{} is disabled in Settings > Providers.",
            provider_display_name(provider)
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Persistence (TypeScript `projectImportRepository.ts`, `projectImportDestinations.ts`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ProjectRow {
    id: String,
    title: String,
    workspace_root: String,
    kind: String,
    owner: Option<String>,
    default_model: Value,
}

struct DbModel {
    /// Live (not deleted) projects.
    projects: Vec<ProjectRow>,
    /// Every thread row: project id and whether it is deleted.
    threads: HashMap<String, (String, bool)>,
}

impl DbModel {
    fn project_visible(&self, project: &ProjectRow, scope: Option<&str>) -> bool {
        scope.map_or(true, |scope| project.owner.as_deref() == Some(scope))
    }

    fn visible_project(&self, id: &str, scope: Option<&str>) -> Option<&ProjectRow> {
        self.projects
            .iter()
            .find(|p| p.id == id && self.project_visible(p, scope))
    }

    fn visible_projects<'a>(
        &'a self,
        scope: Option<&'a str>,
    ) -> impl Iterator<Item = &'a ProjectRow> {
        self.projects
            .iter()
            .filter(move |p| self.project_visible(p, scope))
    }

    /// A live thread in a live project the caller can see.
    fn find_thread(&self, thread_id: &str, scope: Option<&str>) -> Option<String> {
        let (project_id, deleted) = self.threads.get(thread_id)?;
        if *deleted || self.visible_project(project_id, scope).is_none() {
            return None;
        }
        Some(project_id.clone())
    }

    /// A live thread in a live project owned by another client.
    fn thread_owned_elsewhere(&self, thread_id: &str, scope: Option<&str>) -> bool {
        let Some(scope) = scope else {
            return false;
        };
        let Some((project_id, deleted)) = self.threads.get(thread_id) else {
            return false;
        };
        !*deleted
            && self
                .projects
                .iter()
                .any(|p| &p.id == project_id && p.owner.as_deref() != Some(scope))
    }

    /// Same destination liveness rules for preview, deduplication and retries.
    fn find_origin(&self, origin: Option<&Origin>, scope: Option<&str>) -> Option<Origin> {
        let origin = origin?;
        if let Some(project_id) = self.find_thread(&origin.thread_id, scope) {
            return Some(Origin {
                project_id,
                ..origin.clone()
            });
        }
        // A crash after reservation but before thread creation retries the same identity.
        if origin.status == "pending"
            && !self.threads.contains_key(&origin.thread_id)
            && self.visible_project(&origin.project_id, scope).is_some()
        {
            return Some(origin.clone());
        }
        None
    }
}

fn with_db<T>(
    state: &AppState,
    run: impl FnOnce(&saint_sqlite::SqliteStore) -> Result<T, RpcError>,
) -> Result<T, RpcError> {
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| import_error("Database unavailable"))?;
    let guard = db
        .lock()
        .map_err(|_| import_error("Database lock poisoned"))?;
    run(&guard)
}

fn sql_error(error: impl std::fmt::Display) -> RpcError {
    import_error(error.to_string())
}

fn load_model(state: &AppState) -> Result<DbModel, RpcError> {
    with_db(state, |db| {
        let projects = db
            .list_projects_json()
            .map_err(sql_error)?
            .into_iter()
            .filter_map(|row| {
                Some(ProjectRow {
                    id: row["id"].as_str()?.to_string(),
                    title: row["title"].as_str().unwrap_or("").to_string(),
                    workspace_root: row["workspaceRoot"].as_str().unwrap_or("").to_string(),
                    kind: row["kind"].as_str().unwrap_or("project").to_string(),
                    owner: row["ownerClientId"].as_str().map(ToString::to_string),
                    default_model: row["defaultModelSelection"].clone(),
                })
            })
            .collect();
        let conn = db.connection();
        let mut stmt = conn
            .prepare("SELECT thread_id, project_id, deleted_at IS NOT NULL FROM projection_threads")
            .map_err(sql_error)?;
        let threads = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, String>(1)?, r.get::<_, bool>(2)?),
                ))
            })
            .map_err(sql_error)?
            .collect::<Result<HashMap<_, _>, _>>()
            .map_err(sql_error)?;
        Ok(DbModel { projects, threads })
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Origin {
    source_key: String,
    provider: String,
    source_home: String,
    external_id: String,
    project_id: String,
    thread_id: String,
    status: String,
    created_at: String,
}

const ORIGIN_COLUMNS: &str =
    "source_key, provider, source_home, external_id, project_id, thread_id, status, created_at";

fn origin_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Origin> {
    Ok(Origin {
        source_key: r.get(0)?,
        provider: r.get(1)?,
        source_home: r.get(2)?,
        external_id: r.get(3)?,
        project_id: r.get(4)?,
        thread_id: r.get(5)?,
        status: r.get(6)?,
        created_at: r.get(7)?,
    })
}

fn list_origins(conn: &Connection) -> rusqlite::Result<Vec<Origin>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {ORIGIN_COLUMNS} FROM project_import_origins"
    ))?;
    let rows = stmt.query_map([], origin_from_row)?;
    rows.collect()
}

fn find_origin(conn: &Connection, source_key: &str) -> rusqlite::Result<Option<Origin>> {
    conn.query_row(
        &format!("SELECT {ORIGIN_COLUMNS} FROM project_import_origins WHERE source_key = ?1"),
        [source_key],
        origin_from_row,
    )
    .optional()
}

/// Reserves `origin`, replacing a stored origin only when it still points at `replacing`.
fn reserve_origin(
    conn: &Connection,
    origin: &Origin,
    replacing_thread_id: Option<&str>,
) -> rusqlite::Result<Option<Origin>> {
    conn.query_row(
        &format!(
            "INSERT INTO project_import_origins ({ORIGIN_COLUMNS})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7)
             ON CONFLICT(source_key) DO UPDATE SET
               project_id = excluded.project_id, thread_id = excluded.thread_id,
               status = 'pending', created_at = excluded.created_at
             WHERE project_import_origins.thread_id = ?8
             RETURNING {ORIGIN_COLUMNS}"
        ),
        rusqlite::params![
            origin.source_key,
            origin.provider,
            origin.source_home,
            origin.external_id,
            origin.project_id,
            origin.thread_id,
            origin.created_at,
            replacing_thread_id,
        ],
        origin_from_row,
    )
    .optional()
}

fn complete_origin(conn: &Connection, source_key: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE project_import_origins SET status = 'completed' WHERE source_key = ?1",
        [source_key],
    )?;
    Ok(())
}

fn origin_status_for_thread(
    conn: &Connection,
    thread_id: &str,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT status FROM project_import_origins WHERE thread_id = ?1",
        [thread_id],
        |r| r.get(0),
    )
    .optional()
}

/// True while a reserved import has not finished; turns must wait for the native copy.
pub(super) fn is_import_pending(state: &AppState, thread_id: &str) -> Result<bool, RpcError> {
    with_db(state, |db| {
        origin_status_for_thread(db.connection(), thread_id).map_err(sql_error)
    })
    .map(|status| status.as_deref() == Some("pending"))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportedMessage {
    message_id: String,
    role: String,
    text: String,
    created_at: String,
    updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryPage {
    messages: Vec<ImportedMessage>,
    next_cursor: Option<String>,
}

/// Persisted before dispatch so a crash retries exactly the same messages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryState {
    thread_id: String,
    provider: String,
    provider_instance_id: String,
    native_id: String,
    source_home: String,
    source_cwd: String,
    source_created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    cursor: Option<String>,
    before: Option<String>,
    revision: u32,
    pending: Option<HistoryPage>,
}

fn get_history(
    conn: &Connection,
    thread_id: &str,
    revision: u32,
) -> Result<Option<HistoryState>, RpcError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT h.state_json FROM project_import_history h
             JOIN project_import_origins o ON o.thread_id = h.thread_id
             WHERE h.thread_id = ?1 AND h.revision = ?2",
            rusqlite::params![thread_id, revision],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(sql_error))
        .transpose()
}

fn save_history(conn: &Connection, history: &HistoryState) -> Result<(), RpcError> {
    let encoded = serde_json::to_string(history).map_err(sql_error)?;
    conn.execute(
        "INSERT INTO project_import_history (thread_id, revision, state_json) VALUES (?1, ?2, ?3)
         ON CONFLICT(thread_id, revision) DO UPDATE SET state_json = excluded.state_json",
        rusqlite::params![history.thread_id, history.revision, encoded],
    )
    .map_err(sql_error)?;
    Ok(())
}

/// Records the next older page's boundary once, so retries of one cursor return one page.
fn save_older_page_boundary(conn: &Connection, history: &HistoryState) -> Result<(), RpcError> {
    let Some(page) = history.pending.as_ref() else {
        return Ok(());
    };
    let Some(next_cursor) = page.next_cursor.clone() else {
        return Ok(());
    };
    if get_history(conn, &history.thread_id, history.revision + 1)?.is_some() {
        return Ok(());
    }
    save_history(
        conn,
        &HistoryState {
            pending: None,
            cursor: Some(next_cursor),
            before: page
                .messages
                .first()
                .map(|m| m.created_at.clone())
                .or_else(|| history.before.clone()),
            revision: history.revision + 1,
            ..history.clone()
        },
    )
}

/// The native conversation id a stored provider cursor resumes.
fn native_import_id(provider: &str, cursor: &Value) -> Option<String> {
    super::orchestration::native_session_id(provider, cursor)
}

/// `provider:nativeId` of every visible thread already bound to a Codex or Claude conversation.
fn read_known_bindings(
    conn: &Connection,
    model: &DbModel,
    scope: Option<&str>,
) -> Result<HashMap<String, (String, String)>, RpcError> {
    let mut stmt = conn
        .prepare(
            "SELECT r.thread_id, r.provider_name, r.resume_cursor_json
             FROM provider_session_runtime r JOIN projection_threads t ON t.thread_id = r.thread_id",
        )
        .map_err(sql_error)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(sql_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_error)?;
    let mut known = HashMap::new();
    for (thread_id, provider, cursor) in rows {
        if provider != CODEX && provider != CLAUDE {
            continue;
        }
        let Some(project_id) = model.find_thread(&thread_id, scope) else {
            continue;
        };
        let Some(cursor) = cursor.and_then(|c| serde_json::from_str::<Value>(&c).ok()) else {
            continue;
        };
        if let Some(external_id) = native_import_id(&provider, &cursor) {
            known.insert(format!("{provider}:{external_id}"), (project_id, thread_id));
        }
    }
    Ok(known)
}

// ---------------------------------------------------------------------------
// Imported messages (TypeScript `importedThreadMessages.ts`, `claudeHistoryPage.ts`)
// ---------------------------------------------------------------------------

struct PendingMessage {
    message_id: String,
    role: &'static str,
    text: String,
    created_at: Option<i64>,
    updated_at: Option<i64>,
}

/// Codex turn times are Unix seconds; enriched records may use milliseconds or ISO strings.
fn read_timestamp(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => {
            let n = n.as_f64()?;
            let ms = if n.abs() < 1e12 { n * 1000.0 } else { n };
            ms.is_finite().then_some(ms.trunc() as i64)
        }
        Value::String(s) if !s.trim().is_empty() => parse_iso_millis(s),
        _ => None,
    }
}

/// Distinct, increasing milliseconds preserve source order when native times are absent or equal.
fn finalize_imported_messages(
    messages: Vec<PendingMessage>,
    imported_at: &str,
) -> Vec<ImportedMessage> {
    let first_dated = messages
        .iter()
        .enumerate()
        .find_map(|(i, m)| m.created_at.map(|c| (i, c)));
    let mut previous = match first_dated {
        Some((index, created)) => created - index as i64 - 1,
        None => parse_iso_millis(imported_at).unwrap_or_else(|| Utc::now().timestamp_millis()) - 1,
    };
    messages
        .into_iter()
        .filter_map(|m| {
            // The first message of a conversation that Saint started.
            let text = if m.role == "user" {
                crate::harness_policy::without_host_context(&m.text)
            } else {
                &m.text
            };
            if text.is_empty() {
                return None;
            }
            let created = m.created_at.unwrap_or(previous + 1).max(previous + 1);
            previous = created;
            Some(ImportedMessage {
                message_id: m.message_id,
                role: m.role.to_string(),
                text: text.to_string(),
                created_at: iso_from_millis(created)?,
                updated_at: iso_from_millis(created.max(m.updated_at.unwrap_or(created)))?,
            })
        })
        .collect()
}

/// Older pages sort before the already imported newer page.
fn order_older_page(messages: Vec<ImportedMessage>, before: Option<&str>) -> Vec<ImportedMessage> {
    let Some(mut ceiling) = before.and_then(parse_iso_millis) else {
        return messages;
    };
    let mut out: Vec<ImportedMessage> = messages
        .into_iter()
        .rev()
        .filter_map(|m| {
            ceiling = parse_iso_millis(&m.created_at)
                .unwrap_or(ceiling)
                .min(ceiling - 1);
            let at = iso_from_millis(ceiling)?;
            Some(ImportedMessage {
                created_at: at.clone(),
                updated_at: at,
                ..m
            })
        })
        .collect();
    out.reverse();
    out
}

#[derive(Clone, Debug)]
struct CodexTurn {
    id: Option<String>,
    started_at: Value,
    completed_at: Value,
    items: Vec<Value>,
}

fn codex_item_text(item: &Value) -> String {
    if let Some(text) = item["text"].as_str() {
        return text.to_string();
    }
    item["content"]
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter(|p| p["type"] == "text")
                .filter_map(|p| p["text"].as_str())
                .collect::<String>()
        })
        .unwrap_or_default()
}

fn map_codex_turns(
    thread_id: &str,
    imported_at: &str,
    turns: &[CodexTurn],
) -> Vec<ImportedMessage> {
    let mut pending = Vec::new();
    for (turn_index, turn) in turns.iter().enumerate() {
        for (item_index, item) in turn.items.iter().enumerate() {
            let role = match item["type"].as_str() {
                Some("userMessage") => "user",
                Some("agentMessage") => "assistant",
                _ => continue,
            };
            let text = codex_item_text(item);
            if text.trim().is_empty() {
                continue;
            }
            let source_id = item["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    format!(
                        "{}:{item_index}",
                        turn.id.clone().unwrap_or_else(|| turn_index.to_string())
                    )
                });
            let turn_time = if role == "assistant" {
                read_timestamp(&turn.completed_at)
            } else {
                None
            }
            .or_else(|| read_timestamp(&turn.started_at));
            pending.push(PendingMessage {
                message_id: format!("import:{thread_id}:codex:{source_id}"),
                role,
                text,
                created_at: read_timestamp(&item["createdAt"])
                    .or_else(|| read_timestamp(&item["timestamp"]))
                    .or(turn_time),
                updated_at: read_timestamp(&item["updatedAt"]),
            });
        }
    }
    finalize_imported_messages(pending, imported_at)
}

fn map_opencode_messages(
    thread_id: &str,
    imported_at: &str,
    said: Vec<opencode::SavedMessage>,
) -> Vec<ImportedMessage> {
    let pending = said.into_iter().enumerate().map(|(index, said)| {
        let id = if said.id.is_empty() {
            index.to_string()
        } else {
            said.id
        };
        PendingMessage {
            message_id: format!("import:{thread_id}:opencode:{id}"),
            role: if said.by_user { "user" } else { "assistant" },
            text: said.text,
            created_at: said.at,
            updated_at: None,
        }
    });
    finalize_imported_messages(pending.collect(), imported_at)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ClaudeMessage {
    uuid: String,
    role: &'static str,
    text: String,
    timestamp: Option<String>,
}

fn claude_entry_text(entry: &Value) -> String {
    match &entry["message"]["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|p| p["type"] == "text")
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The selected message chain of a Claude transcript: walk parent links back from the newest
/// message (across compaction boundaries), oldest first.
fn read_claude_message_chain(path: &Path) -> io::Result<Vec<ClaudeMessage>> {
    let file = fs::File::open(path)?;
    let mut entries: Vec<Value> = Vec::new();
    let mut by_uuid: HashMap<String, usize> = HashMap::new();
    for_each_transcript_entry(io::BufReader::new(file), |_, entry| {
        if entry.get("isSidechain") == Some(&Value::Bool(true)) {
            return true;
        }
        if let Some(uuid) = entry.get("uuid").and_then(Value::as_str) {
            by_uuid.insert(uuid.to_string(), entries.len());
            entries.push(Value::Object(entry.clone()));
        }
        true
    })?;
    let Some(leaf) = entries
        .iter()
        .rposition(|e| matches!(e["type"].as_str(), Some("user" | "assistant")))
    else {
        return Ok(Vec::new());
    };
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut current = Some(leaf);
    while let Some(index) = current {
        if !visited.insert(index) {
            break;
        }
        chain.push(index);
        let entry = &entries[index];
        let parent = entry["parentUuid"]
            .as_str()
            .or_else(|| entry["logicalParentUuid"].as_str());
        current = parent.and_then(|p| by_uuid.get(p).copied());
    }
    chain.reverse();
    Ok(chain
        .into_iter()
        .filter_map(|index| {
            let entry = &entries[index];
            let role = match entry["type"].as_str() {
                Some("user") => "user",
                Some("assistant") => "assistant",
                _ => return None,
            };
            if entry["isMeta"] == true || entry["isCompactSummary"] == true {
                return None;
            }
            Some(ClaudeMessage {
                uuid: entry["uuid"].as_str().unwrap_or_default().to_string(),
                role,
                text: claude_entry_text(entry),
                timestamp: entry["timestamp"].as_str().map(ToString::to_string),
            })
        })
        .collect())
}

/// `selectClaudeHistoryPage`: up to 20 display messages / 1 MiB ending before `before`.
fn select_claude_history_page(
    messages: &[ClaudeMessage],
    before: Option<&str>,
) -> Result<(Vec<ClaudeMessage>, Option<String>), String> {
    let end = match before {
        None => messages.len(),
        Some(uuid) => messages
            .iter()
            .position(|m| m.uuid == uuid)
            .ok_or_else(|| {
                "The imported Claude history boundary is no longer available.".to_string()
            })?,
    };
    let mut selected: Vec<ClaudeMessage> = Vec::new();
    let mut bytes = 0usize;
    let mut index = end as isize - 1;
    while index >= 0 {
        let message = &messages[index as usize];
        if message.text.trim().is_empty() {
            index -= 1;
            continue;
        }
        let size = json!({
            "type": message.role,
            "uuid": message.uuid,
            "message": { "content": message.text },
        })
        .to_string()
        .len();
        if size > HISTORY_PAGE_BYTES {
            return Err("A Claude message is too large to display during import (over 1 MiB). The native conversation has not been truncated.".to_string());
        }
        if !selected.is_empty() && bytes + size > HISTORY_PAGE_BYTES {
            break;
        }
        selected.push(message.clone());
        bytes += size;
        index -= 1;
        if selected.len() == HISTORY_PAGE_MESSAGES {
            break;
        }
    }
    let next_cursor = if index >= 0 {
        selected.last().map(|m| m.uuid.clone())
    } else {
        None
    };
    selected.reverse();
    Ok((selected, next_cursor))
}

fn map_claude_messages(
    thread_id: &str,
    imported_at: &str,
    messages: &[ClaudeMessage],
) -> Vec<ImportedMessage> {
    let pending = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| !m.text.trim().is_empty())
        .map(|(i, m)| PendingMessage {
            message_id: format!(
                "import:{thread_id}:claude:{}",
                if m.uuid.is_empty() {
                    i.to_string()
                } else {
                    m.uuid.clone()
                }
            ),
            role: m.role,
            text: m.text.clone(),
            created_at: m.timestamp.as_deref().and_then(parse_iso_millis),
            updated_at: None,
        })
        .collect();
    finalize_imported_messages(pending, imported_at)
}

fn read_claude_history_page(
    config_dir: &Path,
    native_id: &str,
    thread_id: &str,
    imported_at: &str,
    cursor: Option<&str>,
    before: Option<&str>,
) -> Result<HistoryPage, String> {
    // Read the independent copy, never the original conversation.
    let files = claude_session_files(config_dir).map_err(|e| e.to_string())?;
    let path = files.get(native_id).ok_or_else(|| {
        "The imported Claude conversation copy is no longer available.".to_string()
    })?;
    let chain = read_claude_message_chain(path).map_err(|e| e.to_string())?;
    let (selected, next_cursor) = select_claude_history_page(&chain, cursor)?;
    Ok(HistoryPage {
        messages: order_older_page(
            map_claude_messages(thread_id, imported_at, &selected),
            before,
        ),
        next_cursor,
    })
}

// ---------------------------------------------------------------------------
// Native copies
// ---------------------------------------------------------------------------

fn to_base36(mut value: u64) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_string();
    }
    let mut out = Vec::new();
    while value > 0 {
        out.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// Claude Code's per-cwd project directory name.
fn claude_project_dir_name(cwd: &str) -> String {
    let mut sanitized = String::with_capacity(cwd.len());
    for c in cwd.chars() {
        if c.is_ascii_alphanumeric() {
            sanitized.push(c);
        } else {
            for _ in 0..c.len_utf16() {
                sanitized.push('-');
            }
        }
    }
    if sanitized.len() <= 200 {
        return sanitized;
    }
    let mut hash: i32 = 0;
    for unit in cwd.encode_utf16() {
        hash = (hash << 5).wrapping_sub(hash).wrapping_add(i32::from(unit));
    }
    format!(
        "{}-{}",
        &sanitized[..200],
        to_base36(u64::from(hash.unsigned_abs()))
    )
}

/// Copies a Claude conversation into a new session (fresh session id and message uuids) in the
/// project directory Claude resolves for `runtime_cwd`, like the Agent SDK's `forkSession`.
fn fork_claude_session(
    config_dir: &Path,
    source_id: &str,
    runtime_cwd: Option<&str>,
) -> Result<String, String> {
    let files = claude_session_files(config_dir).map_err(|e| e.to_string())?;
    let source = files
        .get(source_id)
        .ok_or_else(|| format!("Session {source_id} not found"))?;
    let mut entries: Vec<serde_json::Map<String, Value>> = Vec::new();
    for_each_transcript_entry(
        io::BufReader::new(fs::File::open(source).map_err(|e| e.to_string())?),
        |_, entry| {
            let skipped = entry.get("isSidechain") == Some(&Value::Bool(true))
                || matches!(
                    entry.get("type").and_then(Value::as_str),
                    Some("progress" | "file-history-snapshot")
                );
            if !skipped {
                entries.push(entry.clone());
            }
            true
        },
    )
    .map_err(|e| e.to_string())?;
    let Some(last) = entries.iter().rev().find(|e| {
        matches!(
            e.get("type").and_then(Value::as_str),
            Some("user" | "assistant")
        )
    }) else {
        return Err(format!("Session {source_id} has no messages to fork"));
    };
    let message = last.get("message").unwrap_or(&Value::Null);
    let content = &message["content"];
    let blocks = content.as_array().map(Vec::as_slice).unwrap_or_default();
    let finished = match message.get("stop_reason") {
        Some(reason) => matches!(
            reason.as_str(),
            Some("end_turn" | "stop_sequence" | "max_tokens")
        ),
        None => {
            content.as_str().is_some_and(|s| !s.trim().is_empty())
                || (!blocks.is_empty() && blocks.iter().all(|b| b["type"] == "text"))
        }
    };
    if last["type"] != "assistant" || !finished || blocks.iter().any(|b| b["type"] == "tool_use") {
        return Err(
            "Wait for the source Claude conversation to finish its turn before importing it."
                .into(),
        );
    }
    let fork_id = Uuid::new_v4().to_string();
    let uuids: HashMap<String, String> = entries
        .iter()
        .filter_map(|e| e.get("uuid").and_then(Value::as_str))
        .map(|uuid| (uuid.to_string(), Uuid::new_v4().to_string()))
        .collect();
    let mut body = String::new();
    for mut entry in entries {
        for key in ["uuid", "parentUuid", "logicalParentUuid", "leafUuid"] {
            if let Some(mapped) = entry
                .get(key)
                .and_then(Value::as_str)
                .and_then(|old| uuids.get(old))
            {
                entry.insert(key.to_string(), Value::String(mapped.clone()));
            }
        }
        if entry.contains_key("sessionId") {
            entry.insert("sessionId".to_string(), Value::String(fork_id.clone()));
        }
        body.push_str(&Value::Object(entry).to_string());
        body.push('\n');
    }
    let directory = match runtime_cwd {
        Some(cwd) => config_dir
            .join("projects")
            .join(claude_project_dir_name(cwd)),
        None => source
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| "The Claude conversation has no project directory.".to_string())?,
    };
    fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
    let target = directory.join(format!("{fork_id}.jsonl"));
    let temporary = directory.join(format!(".{fork_id}.jsonl.tmp"));
    let write = || -> io::Result<()> {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, &target)
    };
    if let Err(error) = write() {
        let _ = fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    Ok(fork_id)
}

/// A short-lived `codex app-server` for history discovery and forking.
struct CodexAppServer {
    child: tokio::process::Child,
    _tree: saint_providers::process_tree::ChildTree,
    stdin: tokio::process::ChildStdin,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    next_id: u64,
}

impl CodexAppServer {
    async fn start(
        state: &AppState,
        instance_id: &str,
        codex_home_env: Option<&Path>,
        cwd: Option<&str>,
    ) -> Result<Self, String> {
        let (binary, _) = resolve_configured_binary(state, CODEX, instance_id)
            .ok_or_else(|| "The Codex CLI is not installed or not configured.".to_string())?;
        let mut cmd = crate::provider_runtime::build_spawn_command(&binary);
        let settings = load_settings(state);
        cmd.envs(crate::provider_accounts::environment(
            &state.config,
            &settings,
            instance_id,
        ));
        if let Some(home) = codex_home_env {
            cmd.env("CODEX_HOME", home);
        }
        cmd.arg("app-server")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(cwd) = cwd.filter(|c| Path::new(c).is_dir()) {
            cmd.current_dir(cwd);
        }
        let (mut child, tree) = crate::provider_runtime::spawn_agent(state, &mut cmd)
            .map_err(|e| format!("Failed to start codex app-server: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "codex app-server stdin unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "codex app-server stdout unavailable".to_string())?;
        let mut server = Self {
            child,
            _tree: tree,
            stdin,
            lines: BufReader::new(stdout).lines(),
            next_id: 1,
        };
        server
            .request(
                "initialize",
                json!({
                    "clientInfo": { "name": "saint", "version": env!("CARGO_PKG_VERSION") },
                    "capabilities": { "experimentalApi": true }
                }),
            )
            .await?;
        server
            .send(json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }))
            .await?;
        Ok(server)
    }

    async fn send(&mut self, message: Value) -> Result<(), String> {
        self.stdin
            .write_all(format!("{message}\n").as_bytes())
            .await
            .map_err(|e| format!("codex app-server write failed: {e}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| format!("codex app-server write failed: {e}"))
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?;
        // A one-shot server must stay alive past the start acknowledgement until the
        // requested thread is compacted. The notification can arrive first. Codex 0.179 no longer
        // sends `thread/compacted`: there a compaction is a turn, which can also fail.
        let mut waiting = method == "thread/compact/start";
        let mut acknowledged = None;
        let limit = if waiting {
            opencode::COMPACT_LIMIT
        } else {
            CODEX_RPC_TIMEOUT
        };
        let response = tokio::time::timeout(limit, async {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .map_err(|e| format!("codex app-server read failed: {e}"))?
                    .ok_or_else(|| "codex app-server exited unexpectedly.".to_string())?;
                let Ok(message) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                if message.get("method").is_some() {
                    let ended = message["method"] == "thread/compacted"
                        || message["method"] == "turn/completed";
                    if waiting && ended && message["params"]["threadId"] == params["threadId"] {
                        let turn = &message["params"]["turn"];
                        if matches!(turn["status"].as_str(), Some("failed" | "interrupted")) {
                            let reason = turn["error"]["message"].as_str();
                            return Err(reason
                                .unwrap_or("Codex could not compact the conversation.")
                                .to_string());
                        }
                        waiting = false;
                        if let Some(response) = acknowledged.take() {
                            return Ok(response);
                        }
                    }
                    // Server requests are not expected here; decline them so the server never waits.
                    if let Some(request_id) = message.get("id").cloned() {
                        self.send(json!({
                            "jsonrpc": "2.0",
                            "id": request_id,
                            "error": { "code": -32601, "message": "Unsupported provider request." }
                        }))
                        .await?;
                    }
                    continue;
                }
                if message.get("id").and_then(Value::as_u64) == Some(id) {
                    if waiting && message.get("error").is_none() {
                        acknowledged = Some(message);
                        continue;
                    }
                    return Ok::<Value, String>(message);
                }
            }
        })
        .await
        .map_err(|_| format!("codex app-server did not answer {method}."))??;
        if let Some(error) = response.get("error") {
            return Err(error["message"]
                .as_str()
                .map(ToString::to_string)
                .unwrap_or_else(|| error.to_string()));
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn shutdown(mut self) {
        let _ = self.child.kill().await;
    }

    /// `thread/fork` without turns: an independent continuation of `thread_id`.
    async fn fork(&mut self, thread_id: &str, cwd: Option<&str>) -> Result<String, String> {
        let mut params = json!({
            "threadId": thread_id,
            "approvalPolicy": "untrusted",
            "sandbox": "read-only",
            "excludeTurns": true,
        });
        if let Some(cwd) = cwd {
            params["cwd"] = json!(cwd);
        }
        let result = self.request("thread/fork", params).await?;
        result["thread"]["id"]
            .as_str()
            .or_else(|| result["threadId"].as_str())
            .map(ToString::to_string)
            .ok_or_else(|| "thread/fork response did not include a thread id.".to_string())
    }

    async fn read_turns_page(
        &mut self,
        thread_id: &str,
        cursor: Option<&str>,
    ) -> Result<(Vec<CodexTurn>, Option<String>), String> {
        let mut params = json!({
            "threadId": thread_id,
            "itemsView": "summary",
            "sortDirection": "desc",
            "limit": 1,
        });
        if let Some(cursor) = cursor {
            params["cursor"] = json!(cursor);
        }
        let result = match self.request("thread/turns/list", params).await {
            Ok(result) => result,
            Err(message) => {
                let lower = message.to_lowercase();
                if lower.contains("method not found")
                    || lower.contains("unknown method")
                    || lower.contains("unknown variant")
                    || lower.contains("unsupported")
                    || (lower.contains("invalid") && lower.contains("itemsview"))
                {
                    return Err("This Codex version cannot page imported history. Update the configured Codex CLI and retry.".to_string());
                }
                return Err(message);
            }
        };
        let data = result["data"]
            .as_array()
            .filter(|d| d.len() <= 1)
            .ok_or_else(|| "Codex returned an invalid history page.".to_string())?;
        if data
            .iter()
            .any(|turn| turn["itemsView"].as_str().is_some_and(|v| v != "summary"))
        {
            return Err("This Codex version ignored the requested history view. Update the configured Codex CLI and retry.".to_string());
        }
        let next_cursor = result["nextCursor"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if next_cursor
            .as_deref()
            .is_some_and(|next| Some(next) == cursor || data.is_empty())
        {
            return Err("Codex did not advance the conversation history cursor.".to_string());
        }
        let turns = data
            .iter()
            .map(|turn| CodexTurn {
                id: turn["id"].as_str().map(ToString::to_string),
                started_at: turn["startedAt"].clone(),
                completed_at: turn["completedAt"].clone(),
                items: turn["items"].as_array().cloned().unwrap_or_default(),
            })
            .collect();
        Ok((turns, next_cursor))
    }

    /// Display summaries one turn at a time, newest first, bounded by turns and bytes.
    async fn read_history(
        &mut self,
        thread_id: &str,
        cursor: Option<&str>,
    ) -> Result<(Vec<CodexTurn>, Option<String>), String> {
        let mut turns: Vec<CodexTurn> = Vec::new();
        let mut cursor = cursor.map(ToString::to_string);
        let mut seen: HashSet<String> = cursor.iter().cloned().collect();
        let mut bytes = 0usize;
        for _ in 0..CODEX_HISTORY_PAGE_TURNS {
            let (page, next) = self.read_turns_page(thread_id, cursor.as_deref()).await?;
            let size: usize = page
                .iter()
                .map(|t| Value::Array(t.items.clone()).to_string().len())
                .sum();
            if size > HISTORY_PAGE_BYTES {
                return Err("A Codex message is too large to display during import (over 1 MiB). The native conversation has not been truncated.".to_string());
            }
            if !turns.is_empty() && bytes + size > HISTORY_PAGE_BYTES {
                break;
            }
            turns.extend(page);
            bytes += size;
            cursor = next;
            let Some(current) = cursor.as_ref() else {
                break;
            };
            if !seen.insert(current.clone()) {
                return Err("Codex repeated a conversation history cursor.".to_string());
            }
        }
        turns.reverse();
        Ok((turns, cursor))
    }
}

async fn read_history_page(
    state: &AppState,
    history: &HistoryState,
    source: &ImportSource,
    cursor: Option<&str>,
    before: Option<&str>,
) -> Result<HistoryPage, RpcError> {
    if history.provider == CLAUDE {
        let config_dir = source.home.clone().map_err(import_error)?;
        let history = history.clone();
        let cursor = cursor.map(ToString::to_string);
        let before = before.map(ToString::to_string);
        return tokio::task::spawn_blocking(move || {
            read_claude_history_page(
                &config_dir,
                &history.native_id,
                &history.thread_id,
                &history.source_created_at,
                cursor.as_deref(),
                before.as_deref(),
            )
        })
        .await
        .map_err(|_| import_error("Reading the imported history failed."))?
        .map_err(import_error);
    }
    let mut server = CodexAppServer::start(
        state,
        &source.instance_id,
        source.codex_home_env.as_deref(),
        history.cwd.as_deref(),
    )
    .await
    .map_err(import_error)?;
    let result = server.read_history(&history.native_id, cursor).await;
    server.shutdown().await;
    let (turns, next_cursor) = result.map_err(import_error)?;
    Ok(HistoryPage {
        messages: order_older_page(
            map_codex_turns(&history.thread_id, &history.source_created_at, &turns),
            before,
        ),
        next_cursor,
    })
}

// ---------------------------------------------------------------------------
// Catalog cache and RPC handlers (TypeScript `projectImportRoute.ts`)
// ---------------------------------------------------------------------------

struct CachedProject {
    project: ResolvedProject,
    expires_at: Instant,
}

struct CachedSession {
    session: ResolvedSession,
    project_key: String,
    expires_at: Instant,
}

#[derive(Default)]
struct CatalogCache {
    projects: HashMap<String, CachedProject>,
    sessions: HashMap<String, CachedSession>,
}

fn catalog_cache() -> &'static Mutex<CatalogCache> {
    static CACHE: OnceLock<Mutex<CatalogCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(CatalogCache::default()))
}

/// Serializes destination reservation, project creation and history paging across clients.
fn import_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn cache_key(scope: Option<&str>, key: &str) -> String {
    format!("{}\u{1f}{key}", scope.unwrap_or(""))
}

struct CatalogScan {
    projects: Vec<ResolvedProject>,
    sources: Vec<Value>,
    account_labels: HashMap<String, String>,
    origins: HashMap<String, Origin>,
    known: HashMap<String, (String, String)>,
}

fn scan_catalog(
    state: &AppState,
    providers: &[&'static str],
    scope: Option<&str>,
) -> Result<CatalogScan, RpcError> {
    let settings = load_settings(state);
    let import_sources = resolve_import_sources(&settings, providers, &state.config);
    let mut catalogs = Vec::new();
    let mut sources = Vec::new();
    let mut account_labels = HashMap::new();
    for source in &import_sources {
        let (catalog, error) = match discover_source(source) {
            Ok(catalog) => (Some(catalog), Value::Null),
            Err(message) => (None, Value::String(message)),
        };
        let mut status = json!({
            "provider": source.provider,
            "providerInstanceId": source.instance_id,
            "error": error,
        });
        if let Some(label) = &source.account_label {
            status["accountLabel"] = json!(label);
            account_labels.insert(source.instance_id.clone(), label.clone());
        }
        sources.push(status);
        if let Some(catalog) = catalog {
            catalogs.push(CatalogSource {
                provider: source.provider,
                instance_id: Some(source.instance_id.clone()),
                catalog,
            });
        }
    }
    let model = load_model(state)?;
    let existing: Vec<ExistingProject> = model
        .visible_projects(scope)
        .map(|p| ExistingProject {
            id: p.id.clone(),
            title: p.title.clone(),
            workspace_root: p.workspace_root.clone(),
            kind: p.kind.clone(),
            deleted: false,
        })
        .collect();
    let projects = build_project_import_catalog(&catalogs, &existing).map_err(import_error)?;
    let (origins, known) = with_db(state, |db| {
        let conn = db.connection();
        let origins = list_origins(conn)
            .map_err(sql_error)?
            .iter()
            .filter_map(|origin| model.find_origin(Some(origin), scope))
            .map(|origin| (origin.source_key.clone(), origin))
            .collect();
        Ok((origins, read_known_bindings(conn, &model, scope)?))
    })?;
    if let Ok(mut cache) = catalog_cache().lock() {
        let now = Instant::now();
        cache.projects.retain(|_, v| v.expires_at > now);
        cache.sessions.retain(|_, v| v.expires_at > now);
        for project in &projects {
            for session in &project.threads {
                cache.sessions.insert(
                    cache_key(scope, &session.key),
                    CachedSession {
                        session: session.clone(),
                        project_key: project.key.clone(),
                        expires_at: now + CATALOG_TTL,
                    },
                );
            }
            cache.projects.insert(
                cache_key(scope, &project.key),
                CachedProject {
                    project: project.clone(),
                    expires_at: now + CATALOG_TTL,
                },
            );
        }
    }
    Ok(CatalogScan {
        projects,
        sources,
        account_labels,
        origins,
        known,
    })
}

fn requested_providers(payload: &Value) -> Vec<&'static str> {
    let mut providers = Vec::new();
    for value in payload["providers"].as_array().into_iter().flatten() {
        if let Some(provider) = IMPORT_PROVIDERS
            .iter()
            .find(|p| value.as_str() == Some(**p))
        {
            if !providers.contains(provider) {
                providers.push(*provider);
            }
        }
    }
    providers
}

pub(super) async fn list_project_imports(
    state: Arc<AppState>,
    payload: Value,
    scope: Option<String>,
) -> Result<Value, RpcError> {
    tokio::task::spawn_blocking(move || {
        let providers = requested_providers(&payload);
        let scan = scan_catalog(&state, &providers, scope.as_deref())?;
        let projects: Vec<Value> = scan
            .projects
            .iter()
            .map(|project| {
                json!({
                    "key": project.key,
                    "title": project.title,
                    "workspaceRoot": project.workspace_root,
                    "directoryExists": project.directory_exists,
                    "existingProjectId": project.existing_project_id,
                    "providers": project.providers,
                    "threads": project.threads.iter().map(|session| {
                        let mut thread = json!({
                            "key": session.key,
                            "provider": session.provider,
                            "title": session.native.title,
                            "cwd": session.native.cwd,
                            "createdAt": session.native.created_at,
                            "updatedAt": session.native.updated_at,
                            "archived": session.native.archived,
                            "alreadyImported": scan.origins.get(&session.key).is_some_and(|o| o.status == "completed")
                                || (!scan.origins.contains_key(&session.key)
                                    && scan.known.contains_key(&format!("{}:{}", session.provider, session.native.id))),
                        });
                        if let Some(instance) = &session.instance_id {
                            thread["providerInstanceId"] = json!(instance);
                            if let Some(label) = scan.account_labels.get(instance) {
                                thread["accountLabel"] = json!(label);
                            }
                        }
                        thread
                    }).collect::<Vec<_>>(),
                })
            })
            .collect();
        Ok(json!({ "projects": projects, "sources": scan.sources }))
    })
    .await
    .map_err(|_| import_error("Project discovery failed."))?
}

fn cached_selection(
    scope: Option<&str>,
    project_key: &str,
    thread_key: Option<&str>,
) -> (Option<ResolvedProject>, Option<(ResolvedSession, String)>) {
    let Ok(cache) = catalog_cache().lock() else {
        return (None, None);
    };
    let now = Instant::now();
    let project = cache
        .projects
        .get(&cache_key(scope, project_key))
        .filter(|c| c.expires_at > now)
        .map(|c| c.project.clone());
    let session = thread_key.and_then(|key| {
        cache
            .sessions
            .get(&cache_key(scope, key))
            .filter(|c| c.expires_at > now)
            .map(|c| (c.session.clone(), c.project_key.clone()))
    });
    (project, session)
}

struct ImportRequest {
    project_key: String,
    thread_key: Option<String>,
    workspace_root: Option<String>,
    space_id: Option<String>,
}

fn optional_string(payload: &Value, key: &str) -> Option<String> {
    payload[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn settled(project_id: &str, thread_id: Option<&str>, status: &str) -> Value {
    json!({ "projectId": project_id, "threadId": thread_id, "status": status })
}

pub(super) async fn import_project(
    state: Arc<AppState>,
    payload: Value,
    scope: Option<String>,
) -> Result<Value, RpcError> {
    let request = ImportRequest {
        project_key: optional_string(&payload, "projectKey")
            .ok_or_else(|| RpcError::with_code("projectKey is required", "INVALID_INPUT"))?,
        thread_key: optional_string(&payload, "threadKey"),
        workspace_root: optional_string(&payload, "workspaceRoot"),
        space_id: optional_string(&payload, "spaceId"),
    };
    let _guard = import_lock().lock().await;
    let scope = scope.as_deref();
    let (mut project, mut session) =
        cached_selection(scope, &request.project_key, request.thread_key.as_deref());
    if project.is_none() || (request.thread_key.is_some() && session.is_none()) {
        // An expired or never-listed preview is rebuilt instead of failing the import.
        let rescan_state = state.clone();
        let rescan_scope = scope.map(ToString::to_string);
        tokio::task::spawn_blocking(move || {
            scan_catalog(&rescan_state, &IMPORT_PROVIDERS, rescan_scope.as_deref())
        })
        .await
        .map_err(|_| import_error("Project discovery failed."))??;
        (project, session) =
            cached_selection(scope, &request.project_key, request.thread_key.as_deref());
    }
    let project =
        project.ok_or_else(|| import_error("Refresh the project list before importing."))?;
    let session = match (&request.thread_key, session) {
        (None, _) => None,
        (Some(_), Some((session, project_key))) if project_key == request.project_key => {
            Some(session)
        }
        (Some(_), _) => {
            return Err(import_error(
                "This conversation is no longer in the project preview. Refresh the list.",
            ))
        }
    };
    import_selection(&state, &request, &project, session.as_ref(), scope).await
}

fn find_existing_project<'a>(
    model: &'a DbModel,
    scope: Option<&'a str>,
    workspace_root: &str,
) -> Option<&'a ProjectRow> {
    model.visible_projects(scope).find(|p| {
        p.kind == "project"
            && canonical_import_path(&p.workspace_root)
                .is_ok_and(|root| same_path(&root, workspace_root))
    })
}

struct Reserved {
    project: ProjectRow,
    thread_id: String,
    thread_exists: bool,
    source: ImportSource,
    workspace_root: String,
    directory_exists: bool,
}

async fn import_selection(
    state: &Arc<AppState>,
    request: &ImportRequest,
    selection: &ResolvedProject,
    session: Option<&ResolvedSession>,
    scope: Option<&str>,
) -> Result<Value, RpcError> {
    let reserved = match reserve_destination(state, request, selection, session, scope).await? {
        Ok(reserved) => reserved,
        Err(result) => return Ok(result),
    };
    let session = session.ok_or_else(|| import_error("Missing conversation selection."))?;
    copy_conversation(state, selection, session, reserved, scope).await
}

/// Decides and reserves the destination. `Ok(Err(result))` is an already settled import.
async fn reserve_destination(
    state: &Arc<AppState>,
    request: &ImportRequest,
    selection: &ResolvedProject,
    session: Option<&ResolvedSession>,
    scope: Option<&str>,
) -> Result<Result<Reserved, Value>, RpcError> {
    let mut model = load_model(state)?;
    let stored_origin = match session {
        Some(session) => with_db(state, |db| {
            find_origin(db.connection(), &session.key).map_err(sql_error)
        })?,
        None => None,
    };
    let origin = model.find_origin(stored_origin.as_ref(), scope);
    if origin.is_none() {
        if let Some(stored) = &stored_origin {
            if model.thread_owned_elsewhere(&stored.thread_id, scope) {
                return Err(import_error(
                    "This conversation was already imported by another client.",
                ));
            }
        }
    }
    if let Some(origin) = origin.as_ref().filter(|o| o.status == "completed") {
        return Ok(Err(settled(
            &origin.project_id,
            Some(&origin.thread_id),
            "already-present",
        )));
    }
    let mut import_source = None;
    if let Some(session) = session {
        if origin.is_none() {
            let known = with_db(state, |db| {
                read_known_bindings(db.connection(), &model, scope)
            })?;
            if let Some((project_id, thread_id)) =
                known.get(&format!("{}:{}", session.provider, session.native.id))
            {
                return Ok(Err(settled(project_id, Some(thread_id), "already-present")));
            }
        }
        let settings = load_settings(state);
        ensure_provider_enabled(&settings, session.provider)?;
        let instance_id = session
            .instance_id
            .clone()
            .unwrap_or_else(|| session.provider.to_string());
        let source = resolve_import_sources(&settings, &[session.provider], &state.config)
            .into_iter()
            .find(|s| s.instance_id == instance_id)
            .ok_or_else(|| {
                import_error(
                    "The account this conversation was found in is unavailable. Refresh the list.",
                )
            })?;
        let current_home = resolve_source_home(&source).map_err(import_error)?;
        if !same_path(&current_home, &session.source_home) {
            return Err(import_error(
                "The provider's storage location changed. Refresh the project list.",
            ));
        }
        import_source = Some(source);
    }
    let raw_root = request
        .workspace_root
        .clone()
        .unwrap_or_else(|| selection.workspace_root.clone());
    let expanded = if let Some(rest) = raw_root.strip_prefix("~/") {
        path_string(&state.config.home_dir.join(rest))
    } else {
        raw_root
    };
    if !Path::new(&expanded).is_absolute() {
        return Err(import_error("Choose an absolute project folder path."));
    }
    let workspace_root = canonical_import_path(&expanded).map_err(sql_error)?;
    let directory_exists = import_directory_exists(&workspace_root).map_err(sql_error)?;
    if request.workspace_root.is_some() && !directory_exists {
        return Err(import_error("The selected project folder does not exist."));
    }
    let mut project = match origin.as_ref() {
        Some(origin) => model.visible_project(&origin.project_id, scope).cloned(),
        None => find_existing_project(&model, scope, &workspace_root).cloned(),
    };
    if origin.is_some() && project.is_none() {
        return Err(import_error(
            "The destination project was removed while this import was pending.",
        ));
    }
    if let (Some(_), Some(project)) = (origin.as_ref(), project.as_ref()) {
        let reserved_root = canonical_import_path(&project.workspace_root).map_err(sql_error)?;
        if !same_path(&reserved_root, &workspace_root) {
            return Err(import_error(format!(
                "This interrupted import keeps its original destination. Retry using {}.",
                project.workspace_root
            )));
        }
    }
    if project.is_none() {
        let project_id = Uuid::new_v4().to_string();
        let mut command = json!({
            "type": "project.create",
            "commandId": Uuid::new_v4().to_string(),
            "projectId": project_id,
            "title": selection.title,
            "workspaceRoot": workspace_root,
            "kind": "project",
            "defaultModelSelection": Value::Null,
            "createdAt": now_iso(),
        });
        if let Some(space_id) = &request.space_id {
            command["spaceId"] = json!(space_id);
        }
        let created = dispatch_command_scoped(state.clone(), command, scope).await;
        model = load_model(state)?;
        project = model.visible_project(&project_id, scope).cloned();
        if let Err(error) = created {
            project = find_existing_project(&model, scope, &workspace_root).cloned();
            if project.is_none() {
                return Err(error);
            }
        }
    }
    let project =
        project.ok_or_else(|| import_error("The imported project could not be loaded."))?;
    let (Some(session), Some(source)) = (session, import_source) else {
        return Ok(Err(settled(&project.id, None, "project-linked")));
    };
    let origin = match origin {
        Some(origin) => origin,
        None => {
            let candidate = Origin {
                source_key: session.key.clone(),
                provider: session.provider.to_string(),
                source_home: session.source_home.clone(),
                external_id: session.native.id.clone(),
                project_id: project.id.clone(),
                thread_id: Uuid::new_v4().to_string(),
                status: "pending".to_string(),
                created_at: now_iso(),
            };
            let replacing = stored_origin.as_ref().map(|o| o.thread_id.as_str());
            with_db(state, |db| {
                reserve_origin(db.connection(), &candidate, replacing).map_err(sql_error)
            })?
            .ok_or_else(|| {
                import_error("The import destination changed. Refresh the project list and retry.")
            })?;
            candidate
        }
    };
    let thread = model.threads.get(&origin.thread_id);
    if thread.is_some_and(|(_, deleted)| *deleted) {
        return Err(import_error(
            "The import destination was removed. Retry to create a new conversation copy.",
        ));
    }
    Ok(Ok(Reserved {
        project,
        thread_id: origin.thread_id,
        thread_exists: thread.is_some(),
        source,
        workspace_root,
        directory_exists,
    }))
}

fn default_model_for(provider: &str) -> &'static str {
    // TypeScript `DEFAULT_MODEL_BY_PROVIDER`.
    if provider == CODEX {
        saint_contracts::DEFAULT_CODEX_MODEL
    } else {
        "claude-opus-5-5"
    }
}

struct ExistingBinding {
    instance: Option<String>,
    provider: String,
    cursor: Value,
    payload: Value,
}

fn read_binding(state: &AppState, thread_id: &str) -> Result<Option<ExistingBinding>, RpcError> {
    with_db(state, |db| {
        db.connection()
            .query_row(
                "SELECT provider_name, resume_cursor_json, runtime_payload_json, provider_instance_id
                 FROM provider_session_runtime WHERE thread_id = ?1",
                [thread_id],
                |r| {
                    let parse = |raw: Option<String>| {
                        raw.and_then(|s| serde_json::from_str::<Value>(&s).ok())
                            .unwrap_or(Value::Null)
                    };
                    Ok(ExistingBinding {
                        instance: r.get(3)?,
                        provider: r.get(0)?,
                        cursor: parse(r.get(1)?),
                        payload: parse(r.get(2)?),
                    })
                },
            )
            .optional()
            .map_err(sql_error)
    })
}

/// `free` says that no turn has the thread, which the caller made sure of by taking it.
pub(super) async fn compact_thread(
    state: &AppState,
    id: &str,
    free: bool,
) -> Result<Value, RpcError> {
    if id.is_empty() {
        return Err(RpcError::with_code(
            "Missing required field: threadId",
            "INVALID_INPUT",
        ));
    }
    let binding = read_binding(state, id)?.ok_or_else(|| {
        RpcError::exception("Error", format!(
            "Provider validation failed in ProviderService.compactThread: Cannot route thread '{id}' because no persisted provider binding exists."
        ))
    })?;
    let (_, cwd) = crate::pr_auto_fix::resolve_thread_cwd(state, id)?;
    compact_bound_thread(state, id, Path::new(&cwd), binding, free).await
}

/// Compacts a Codex or OpenCode conversation until `until` ends, which stops Codex. OpenCode
/// finishes: a server of the user's own would go on without Saint.
pub(super) async fn compact_idle(
    state: &AppState,
    id: &str,
    until: impl std::future::Future<Output = ()>,
) -> Result<(), RpcError> {
    let binding = read_binding(state, id)?
        .ok_or_else(|| import_error("The provider has no saved conversation."))?;
    let (_, cwd) = crate::pr_auto_fix::resolve_thread_cwd(state, id)?;
    if compact_natively(state, id, Path::new(&cwd), &binding, until).await? {
        show_compaction(state, id);
    }
    Ok(())
}

async fn compact_bound_thread(
    state: &AppState,
    id: &str,
    cwd: &Path,
    binding: ExistingBinding,
    free: bool,
) -> Result<Value, RpcError> {
    if !matches!(binding.provider.as_str(), CODEX | OPENCODE) {
        return Err(RpcError::with_code(
            format!(
                "Context compaction is unavailable for provider '{}'.",
                binding.provider
            ),
            "UNSUPPORTED",
        ));
    }
    if !free
        || state.turn_runtime.has_active_turn(id).await
        || state.turn_runtime.has_queued_turns(id).await
    {
        return Err(import_error(
            "Wait for the conversation to become idle before compacting.",
        ));
    }
    compact_natively(state, id, cwd, &binding, std::future::pending()).await?;
    show_compaction(state, id);
    Ok(Value::Null)
}

/// Whether it was done, and not stopped by `until`.
async fn compact_natively(
    state: &AppState,
    id: &str,
    cwd: &Path,
    binding: &ExistingBinding,
    until: impl std::future::Future<Output = ()>,
) -> Result<bool, RpcError> {
    if binding.provider == OPENCODE {
        compact_opencode_thread(state, id, cwd, binding).await?;
        return Ok(true);
    }
    let native = native_import_id(CODEX, &binding.cursor)
        .ok_or_else(|| import_error("Missing Codex resume thread ID."))?;
    let instance = binding.instance.as_deref().unwrap_or(CODEX);
    let home = codex_home(&state.config, &load_settings(state), instance).map_err(import_error)?;
    let mut server = CodexAppServer::start(state, instance, home.as_deref(), cwd.to_str())
        .await
        .map_err(import_error)?;
    let compacted = async {
        let resumed = server.request("thread/resume",json!({
            "threadId":native, "cwd":cwd, "approvalPolicy":"untrusted", "sandbox":"read-only",
        })).await?;
        if resumed["thread"]["id"] != native {
            return Err("Codex did not resume the requested conversation.".to_string());
        }
        server
            .request("thread/compact/start", json!({"threadId":native}))
            .await?;
        Ok(true)
    };
    let result = tokio::select! {
        result = compacted => result,
        () = until => Ok(false),
    };
    server.shutdown().await;
    result.map_err(import_error)
}

/// The row that a compaction during a turn leaves too.
pub(super) fn show_compaction(state: &AppState, id: &str) {
    let (tone, kind, summary, payload) = crate::codex_notices::compaction(true);
    super::orchestration::emit_activity(state, id, "", tone, kind, &summary, payload);
}

async fn compact_opencode_thread(
    state: &AppState,
    id: &str,
    cwd: &Path,
    binding: &ExistingBinding,
) -> Result<(), RpcError> {
    let session = native_import_id(OPENCODE, &binding.cursor)
        .ok_or_else(|| import_error("Missing OpenCode session ID."))?;
    let thread = with_db(state, |db| db.get_thread_shell_json(id).map_err(sql_error))?;
    let selection = thread.map(|mut thread| thread["modelSelection"].take());
    let selection = selection.filter(|selection| selection["provider"] == OPENCODE);
    let selection = selection.unwrap_or_default();
    let model = selection["model"].as_str().unwrap_or_default();
    let instance = binding.instance.as_deref().unwrap_or(OPENCODE);
    let account = opencode_account(state, instance, Some(model))?;
    opencode::compact(state, &account, &cwd.to_string_lossy(), &session, model)
        .await
        .map_err(import_error)
}

fn opencode_account(
    state: &AppState,
    instance: &str,
    model: Option<&str>,
) -> Result<opencode::Account, RpcError> {
    let binary = resolve_configured_binary(state, OPENCODE, instance);
    let (binary, _) =
        binary.ok_or_else(|| import_error("OpenCode CLI is not installed on this host."))?;
    let settings = load_settings(state);
    opencode::Account::for_model(&state.config, &settings, instance, binary, model)
        .map_err(import_error)
}

#[tokio::test]
async fn compact_waits_for_the_bound_thread_and_preserves_resume_id() {
    let root = std::env::temp_dir().join(format!("saint-compact-{}", Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let mut state = AppState::with_db(None, Some(root.join("test.sqlite")));
    let config = Arc::make_mut(&mut state.config);
    config.home_dir = root.clone();
    config.settings_path = root.join("settings.json");
    fs::write(
        &config.settings_path,
        json!({"providers":{"codex":{"binaryPath":"node","homePath":root}}}).to_string(),
    )
    .unwrap();
    // Node receives the same "app-server" argument as Codex, in this test's isolated cwd.
    fs::write(
        root.join("app-server"),
        r#"
        const send = o => console.log(JSON.stringify(o));
        require("node:readline").createInterface({input:process.stdin}).on("line", line => {
          const {id,method,params} = JSON.parse(line);
          if (method === "initialize") send({id,result:{}});
          if (method === "thread/resume") send({id,result:{thread:{id:params.threadId}}});
          if (method === "thread/compact/start") {
            const notify = threadId => send({method:"thread/compacted",params:{threadId}});
            notify("other");
            if (params.threadId === "early") notify("early");
            send({id,result:{}});
            if (params.threadId === "late") notify("late");
            const ended = turn => send({method:"turn/completed",params:{threadId:params.threadId,turn}});
            if (params.threadId === "turn") ended({status:"completed"});
            if (params.threadId === "failed") ended({status:"failed",error:{message:"too long"}});
            process.stdin.destroy();
          }
        });
    "#,
    )
    .unwrap();
    for native_id in ["wrong", "early", "late", "turn", "failed"] {
        bind_native_copy(
            &state,
            &BindingInput {
                runtime_mode: IMPORT_RUNTIME_MODE,
                thread_id: "local",
                provider: CODEX,
                instance_id: CODEX,
                native_id,
                source_id: "original",
                source_cwd: root.to_str().unwrap(),
                cwd: root.to_str(),
            },
        )
        .unwrap();
        let missing = compact_thread(&state, "missing", true).await.unwrap_err();
        assert!(missing.message.contains("no persisted provider binding"));
        let binding = read_binding(&state, "local").unwrap().unwrap();
        let result = compact_bound_thread(&state, "local", &root, binding, true).await;
        let refused = ["wrong", "failed"].contains(&native_id);
        assert_eq!(result.is_ok(), !refused, "{result:?}");
        if native_id == "failed" {
            assert!(result.unwrap_err().message.contains("too long"));
        }
        assert_eq!(
            read_binding(&state, "local").unwrap().unwrap().cursor["threadId"],
            native_id
        );
    }
    drop(state);
    let _ = fs::remove_dir_all(root);
}

struct BindingInput<'a> {
    runtime_mode: &'a str,
    thread_id: &'a str,
    provider: &'a str,
    instance_id: &'a str,
    native_id: &'a str,
    source_id: &'a str,
    source_cwd: &'a str,
    cwd: Option<&'a str>,
}

fn bind_native_copy(state: &AppState, input: &BindingInput<'_>) -> Result<(), RpcError> {
    let cursor = if input.provider == CODEX {
        json!({ "threadId": input.native_id })
    } else {
        json!({ "sessionId": input.native_id, "resume": input.native_id })
    };
    let payload = json!({
        "importExternalThreadId": input.source_id,
        "importSourceCwd": input.source_cwd,
        "cwd": input.cwd,
        "providerInstanceId": input.instance_id,
        "lastRuntimeEvent": "provider.thread.imported",
    });
    with_db(state, |db| {
        db.upsert_provider_session_runtime(
            input.thread_id,
            input.provider,
            Some(input.instance_id),
            input.runtime_mode,
            "stopped",
            Some(&cursor.to_string()),
            Some(&payload.to_string()),
            &now_iso(),
        )
        .map_err(sql_error)
    })
}

/// Writes one batch of imported history as native transcript messages, once per command id.
fn apply_message_batch(
    state: &AppState,
    thread_id: &str,
    messages: &[ImportedMessage],
    command_id: &str,
) -> Result<i64, RpcError> {
    let already_applied = with_db(state, |db| {
        db.get_command_receipt(command_id)
            .map(|r| r.is_some_and(|r| r.status == "accepted"))
            .map_err(sql_error)
    })?;
    if already_applied {
        return Ok(0);
    }
    with_db(state, |db| {
        for message in messages {
            db.upsert_thread_message_full(
                thread_id,
                &message.message_id,
                None,
                &message.role,
                &message.text,
                false,
                None,
                None,
                None,
                "native",
                None,
                None,
                &message.created_at,
                &message.updated_at,
            )
            .map_err(sql_error)?;
        }
        Ok(())
    })?;
    let mut sequence = 0;
    for message in messages {
        sequence = emit_domain_event(
            state,
            "thread",
            thread_id,
            "thread.message-sent",
            Some(command_id),
            json!({
                "threadId": thread_id,
                "messageId": message.message_id,
                "role": message.role,
                "text": message.text,
                "turnId": Value::Null,
                "streaming": false,
                "source": "native",
                "createdAt": message.created_at,
                "updatedAt": message.updated_at,
            }),
        );
    }
    with_db(state, |db| {
        db.insert_command_receipt(command_id, "thread", thread_id, sequence, "accepted", None)
            .map_err(sql_error)
    })?;
    Ok(sequence)
}

fn apply_initial_history_page(state: &AppState, history: &HistoryState) -> Result<(), RpcError> {
    let Some(page) = history.pending.as_ref() else {
        return Ok(());
    };
    let mut sequence = 0;
    for (batch_index, batch) in page.messages.chunks(HISTORY_APPLY_BATCH).enumerate() {
        let offset = batch_index * HISTORY_APPLY_BATCH;
        let command_id = format!("project-import:{}:history:0:{offset}", history.thread_id);
        sequence = sequence.max(apply_message_batch(
            state,
            &history.thread_id,
            batch,
            &command_id,
        )?);
    }
    with_db(state, |db| {
        let conn = db.connection();
        save_older_page_boundary(conn, history)?;
        save_history(
            conn,
            &HistoryState {
                pending: None,
                cursor: page.next_cursor.clone(),
                ..history.clone()
            },
        )
    })?;
    if sequence > 0 {
        emit_shell_thread_upserted(state, &history.thread_id, sequence);
    }
    Ok(())
}

fn set_session_stopped(
    state: &AppState,
    thread_id: &str,
    provider: &str,
    instance_id: &str,
    runtime_mode: &str,
) -> Result<(), RpcError> {
    let now = now_iso();
    with_db(state, |db| {
        db.upsert_thread_session(
            thread_id,
            "stopped",
            Some(provider),
            Some(instance_id),
            runtime_mode,
            None,
            None,
            &now,
        )
        .map_err(sql_error)
    })?;
    let sequence = emit_domain_event(
        state,
        "thread",
        thread_id,
        "thread.session-set",
        None,
        json!({
            "threadId": thread_id,
            "session": {
                "threadId": thread_id,
                "status": "stopped",
                "providerName": provider,
                "providerInstanceId": instance_id,
                "runtimeMode": runtime_mode,
                "activeTurnId": Value::Null,
                "lastError": Value::Null,
                "lastActivityAt": now,
                "lastProgressAt": now,
                "updatedAt": now,
            },
            "createdAt": now,
        }),
    );
    emit_shell_thread_upserted(state, thread_id, sequence);
    Ok(())
}

/// Workspace paths the imported thread resumes in.
struct ImportWorkspace {
    worktree_path: Option<String>,
    working_directory: Option<String>,
}

fn import_workspace(
    session: &ResolvedSession,
    selection: &ResolvedProject,
    workspace_root: &str,
) -> ImportWorkspace {
    let source_cwd = &session.native.cwd;
    let source_working_directory = import_directory_exists(source_cwd)
        .unwrap_or(false)
        .then(|| canonical_import_path(source_cwd).ok())
        .flatten();
    let workspace = source_working_directory
        .as_deref()
        .and_then(|cwd| find_import_git_workspace(cwd).ok().flatten());
    let relinked = !same_path(workspace_root, &selection.workspace_root);
    let original_working_directory = match (&workspace, &source_working_directory) {
        (
            Some(GitWorkspace {
                root,
                worktree: Some(worktree),
            }),
            Some(cwd),
        ) => Some(worktree_origin(root, worktree, cwd)),
        _ => source_working_directory.clone(),
    };
    let worktree_path = match (&workspace, &original_working_directory) {
        (
            Some(GitWorkspace {
                worktree: Some(worktree),
                ..
            }),
            Some(original),
        ) if !relinked && is_within(original, workspace_root) => Some(worktree.clone()),
        _ => None,
    };
    let working_directory = source_working_directory
        .filter(|cwd| !relinked && (worktree_path.is_some() || is_within(cwd, workspace_root)));
    ImportWorkspace {
        worktree_path,
        working_directory,
    }
}

async fn copy_conversation(
    state: &Arc<AppState>,
    selection: &ResolvedProject,
    session: &ResolvedSession,
    reserved: Reserved,
    scope: Option<&str>,
) -> Result<Value, RpcError> {
    let Reserved {
        project,
        thread_id,
        thread_exists,
        source,
        workspace_root,
        directory_exists,
    } = reserved;
    let provider = session.provider;
    let project_default = &project.default_model;
    // The copy lives in the source account, so only that account's default applies.
    let model_selection = if project_default["provider"] == provider
        && project_default["instanceId"]
            .as_str()
            .or_else(|| project_default["provider"].as_str())
            == Some(source.instance_id.as_str())
    {
        project_default.clone()
    } else {
        let mut selection = json!({ "provider": provider, "model": default_model_for(provider) });
        if !source.is_default {
            selection["instanceId"] = json!(source.instance_id);
        }
        selection
    };
    let workspace = import_workspace(session, selection, &workspace_root);
    if !thread_exists {
        let mut command = json!({
            "type": "thread.create",
            "commandId": format!("project-import:{thread_id}:create"),
            "threadId": thread_id,
            "projectId": project.id,
            "title": session.native.title,
            "modelSelection": model_selection,
            "runtimeMode": IMPORT_RUNTIME_MODE,
            "interactionMode": "default",
            "envMode": if workspace.worktree_path.is_some() { "worktree" } else { "local" },
            "branch": Value::Null,
            "worktreePath": workspace.worktree_path,
            "createdAt": session.native.created_at,
        });
        if let Some(working_directory) = &workspace.working_directory {
            command["workingDirectory"] = json!(working_directory);
        }
        dispatch_command_scoped(state.clone(), command, scope).await?;
    }
    // The directory this server launches the provider in for the thread.
    let runtime_cwd = workspace
        .worktree_path
        .clone()
        .or_else(|| workspace.working_directory.clone())
        .or_else(|| directory_exists.then(|| workspace_root.clone()));

    // The ledger and native binding survive failures: a retry resumes this frozen copy.
    let existing_history = with_db(state, |db| get_history(db.connection(), &thread_id, 0))?;
    let binding = read_binding(state, &thread_id)?;
    let bound_native_id = match &binding {
        Some(binding)
            if binding.provider == provider
                && binding.payload["importExternalThreadId"].as_str()
                    == Some(session.native.id.as_str()) =>
        {
            native_import_id(provider, &binding.cursor)
        }
        Some(binding) if native_import_id(&binding.provider, &binding.cursor).is_some() => {
            return Err(import_error(
                "The target conversation already has a different provider binding.",
            ));
        }
        _ => None,
    };
    let native_id = match (existing_history.as_ref(), bound_native_id) {
        (Some(history), Some(bound)) if history.native_id != bound => {
            return Err(import_error(
                "The imported native copy changed unexpectedly.",
            ));
        }
        (Some(history), _) => history.native_id.clone(),
        (None, Some(bound)) => bound,
        (None, None) => {
            fork_native_conversation(state, &source, session, runtime_cwd.as_deref()).await?
        }
    };
    if native_id == session.native.id {
        return Err(import_error(
            "The provider did not create an independent conversation copy.",
        ));
    }
    bind_native_copy(
        state,
        &BindingInput {
            runtime_mode: IMPORT_RUNTIME_MODE,
            thread_id: &thread_id,
            provider,
            instance_id: &source.instance_id,
            native_id: &native_id,
            source_id: &session.native.id,
            source_cwd: &session.native.cwd,
            cwd: runtime_cwd.as_deref(),
        },
    )?;
    let history = match existing_history {
        Some(history) => history,
        None => {
            let mut history = HistoryState {
                thread_id: thread_id.clone(),
                provider: provider.to_string(),
                provider_instance_id: source.instance_id.clone(),
                native_id,
                source_home: session.source_home.clone(),
                source_cwd: session.native.cwd.clone(),
                source_created_at: session.native.created_at.clone(),
                cwd: runtime_cwd.clone(),
                cursor: None,
                before: None,
                revision: 0,
                pending: None,
            };
            history.pending = Some(read_history_page(state, &history, &source, None, None).await?);
            with_db(state, |db| save_history(db.connection(), &history))?;
            history
        }
    };
    apply_initial_history_page(state, &history)?;
    set_session_stopped(
        state,
        &thread_id,
        provider,
        &source.instance_id,
        IMPORT_RUNTIME_MODE,
    )?;
    if session.native.archived {
        dispatch_command_scoped(
            state.clone(),
            json!({
                "type": "thread.archive",
                "commandId": format!("project-import:{thread_id}:archive"),
                "threadId": thread_id,
            }),
            scope,
        )
        .await?;
    }
    with_db(state, |db| {
        complete_origin(db.connection(), &session.key).map_err(sql_error)
    })?;
    // Republish the thread so clients see its imported-history provenance.
    let sequence = state.event_seq.load(std::sync::atomic::Ordering::SeqCst);
    emit_shell_thread_upserted(state, &thread_id, sequence);
    Ok(settled(&project.id, Some(&thread_id), "imported"))
}

pub(super) async fn import_thread(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let id =
        optional_string(payload, "threadId").ok_or_else(|| import_error("Missing threadId."))?;
    let external = optional_string(payload, "externalId")
        .ok_or_else(|| import_error("Missing externalId."))?;
    let _guard = import_lock().lock().await;
    let target = || {
        with_db(state, |db| {
            let thread = db
                .get_thread_shell_json(&id)
                .map_err(sql_error)?
                .ok_or_else(|| import_error("Thread not found."))?;
            if db
                .get_thread_session_json(&id)
                .map_err(sql_error)?
                .is_some_and(|s| s["status"] != "stopped")
            {
                return Err(import_error(
                    "Thread already has an active provider session.",
                ));
            }
            let project = db
                .get_project_json(thread["projectId"].as_str().unwrap_or_default())
                .map_err(sql_error)?
                .ok_or_else(|| import_error("Project not found."))?;
            let cwd = optional_string(&thread, "worktreePath")
                .or_else(|| optional_string(&thread, "workingDirectory"))
                .or_else(|| optional_string(&project, "workspaceRoot"))
                .ok_or_else(|| import_error("Missing workspace root."))?;
            Ok((thread, cwd))
        })
    };
    let (thread, cwd) = target()?;
    let selection = &thread["modelSelection"];
    let provider = match selection["provider"].as_str() {
        Some(CLAUDE) => CLAUDE,
        Some(CODEX) => CODEX,
        Some(OPENCODE) => OPENCODE,
        _ => {
            return Err(RpcError::with_code(
                "Thread import is unavailable for this provider.",
                "UNSUPPORTED",
            ))
        }
    };
    let instance = selection["instanceId"].as_str().unwrap_or(provider);
    let mode = thread["runtimeMode"]
        .as_str()
        .unwrap_or(IMPORT_RUNTIME_MODE);
    let settings = load_settings(state);
    ensure_provider_enabled(&settings, provider)?;
    let source = resolve_import_sources(&settings, &[provider], &state.config)
        .into_iter()
        .find(|s| s.instance_id == instance)
        .ok_or_else(|| import_error("Provider instance unavailable."))?;
    let imported_at = now_iso();
    let (native_id, messages) = if provider == CLAUDE {
        if !is_claude_session_file_name(&format!("{external}.jsonl")) {
            return Err(import_error("Invalid Claude session ID."));
        }
        let home = source.home.map_err(import_error)?;
        let directory = home.join("projects").join(claude_project_dir_name(&cwd));
        let path = directory.join(format!("{external}.jsonl"));
        let chain = tokio::task::spawn_blocking(move || {
            if !crate::client_access::is_real_path_within(&home, &path)
                || !crate::client_access::is_real_path_within(&directory, &path)
            {
                return Err(import_error("Claude transcript is outside this workspace."));
            }
            read_claude_message_chain(&path)
                .map_err(|_| import_error("Claude session not found for this workspace."))
        })
        .await
        .map_err(|_| import_error("Reading Claude session failed."))??;
        if chain.is_empty() {
            return Err(import_error(
                "Claude session contains no readable messages.",
            ));
        }
        (
            external.clone(),
            map_claude_messages(&id, &imported_at, &chain),
        )
    } else if provider == OPENCODE {
        let account = opencode_account(state, instance, None)?;
        let said = opencode::read(state, &account, &cwd, &external).await;
        let said = said.map_err(import_error)?;
        (
            external.clone(),
            map_opencode_messages(&id, &imported_at, said),
        )
    } else {
        source.home.map_err(import_error)?;
        let mut server = CodexAppServer::start(
            state,
            instance,
            source.codex_home_env.as_deref(),
            Some(&cwd),
        )
        .await
        .map_err(import_error)?;
        let result = async {
            let fork = server.fork(&external, Some(&cwd)).await?;
            let mut cursor = None;
            let mut seen = HashSet::new();
            let mut turns = Vec::new();
            loop {
                let (page, next) = server.read_history(&fork, cursor.as_deref()).await?;
                turns.extend(page);
                let Some(next) = next else { break };
                if !seen.insert(next.clone()) {
                    return Err("Repeated Codex history cursor.".to_string());
                }
                cursor = Some(next);
            }
            Ok((fork, map_codex_turns(&id, &imported_at, &turns)))
        }
        .await;
        server.shutdown().await;
        result.map_err(import_error)?
    };
    let (current, current_cwd) = target()?;
    if current_cwd != cwd
        || current["modelSelection"] != *selection
        || current["runtimeMode"] != mode
        || state.turn_runtime.has_active_turn(&id).await
    {
        return Err(import_error("Thread changed during import."));
    }
    for (index, batch) in messages.chunks(HISTORY_APPLY_BATCH).enumerate() {
        apply_message_batch(
            state,
            &id,
            batch,
            &format!("thread-import:{id}:{native_id}:{index}"),
        )?;
    }
    bind_native_copy(
        state,
        &BindingInput {
            runtime_mode: mode,
            thread_id: &id,
            provider,
            instance_id: instance,
            native_id: &native_id,
            source_id: &external,
            source_cwd: &cwd,
            cwd: Some(&cwd),
        },
    )?;
    crate::rpc::orchestration::forget_claude_session(state, &id);
    set_session_stopped(state, &id, provider, instance, mode)?;
    Ok(json!({"threadId":id}))
}

async fn fork_native_conversation(
    state: &AppState,
    source: &ImportSource,
    session: &ResolvedSession,
    runtime_cwd: Option<&str>,
) -> Result<String, RpcError> {
    if session.provider == CLAUDE {
        let config_dir = source.home.clone().map_err(import_error)?;
        let source_id = session.native.id.clone();
        let cwd = runtime_cwd.map(ToString::to_string);
        return tokio::task::spawn_blocking(move || {
            fork_claude_session(&config_dir, &source_id, cwd.as_deref())
        })
        .await
        .map_err(|_| import_error("Copying the Claude conversation failed."))?
        .map_err(import_error);
    }
    let mut server = CodexAppServer::start(
        state,
        &source.instance_id,
        source.codex_home_env.as_deref(),
        runtime_cwd,
    )
    .await
    .map_err(import_error)?;
    let result = server.fork(&session.native.id, runtime_cwd).await;
    server.shutdown().await;
    result.map_err(import_error)
}

pub(super) async fn load_project_import_history(
    state: Arc<AppState>,
    payload: Value,
) -> Result<Value, RpcError> {
    let thread_id = payload["threadId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::with_code("threadId is required", "INVALID_INPUT"))?
        .to_string();
    let cursor = payload["cursor"].as_str().map(ToString::to_string);
    let _guard = import_lock().lock().await;
    let model = load_model(&state)?;
    if !model
        .threads
        .get(&thread_id)
        .is_some_and(|(_, deleted)| !deleted)
    {
        return Err(import_error("The imported conversation no longer exists."));
    }
    let completed = with_db(&state, |db| {
        origin_status_for_thread(db.connection(), &thread_id).map_err(sql_error)
    })?
    .is_some_and(|status| status == "completed");
    if !completed {
        return Ok(json!({ "nextCursor": Value::Null, "messages": [] }));
    }
    let Some(cursor) = cursor else {
        let initial = with_db(&state, |db| get_history(db.connection(), &thread_id, 0))?;
        let next = initial.and_then(|h| h.cursor).map(|_| "1");
        return Ok(json!({ "nextCursor": next, "messages": [] }));
    };
    let revision = cursor
        .parse::<u32>()
        .ok()
        .filter(|r| *r >= 1 && r.to_string() == cursor)
        .ok_or_else(|| import_error("Invalid imported history cursor."))?;
    let mut history = with_db(&state, |db| {
        get_history(db.connection(), &thread_id, revision)
    })?
    .filter(|h| h.cursor.is_some())
    .ok_or_else(|| import_error("This imported history page is unavailable."))?;
    if history.pending.is_none() {
        let settings = load_settings(&state);
        ensure_provider_enabled(&settings, &history.provider)?;
        let provider = IMPORT_PROVIDERS
            .iter()
            .copied()
            .find(|p| *p == history.provider)
            .ok_or_else(|| import_error("This imported history page is unavailable."))?;
        let source = resolve_import_sources(&settings, &[provider], &state.config)
            .into_iter()
            .find(|s| s.instance_id == history.provider_instance_id)
            .ok_or_else(|| {
                import_error("The source account is unavailable. Enable it to load older messages.")
            })?;
        let current_home = resolve_source_home(&source).map_err(import_error)?;
        if !same_path(&current_home, &history.source_home) {
            return Err(import_error(
                "The source account's history location changed. Restore it to load older messages.",
            ));
        }
        let page = read_history_page(
            &state,
            &history,
            &source,
            history.cursor.as_deref(),
            history.before.as_deref(),
        )
        .await?;
        if page.next_cursor == history.cursor {
            return Err(import_error(
                "The provider did not advance the history cursor.",
            ));
        }
        history.pending = Some(page);
        with_db(&state, |db| save_history(db.connection(), &history))?;
    }
    // Display pages are cached apart from live messages: retrying one cursor returns one page.
    with_db(&state, |db| {
        save_older_page_boundary(db.connection(), &history)
    })?;
    let page = history.pending.unwrap_or(HistoryPage {
        messages: Vec::new(),
        next_cursor: None,
    });
    Ok(json!({
        "nextCursor": page.next_cursor.map(|_| (revision + 1).to_string()),
        "messages": page.messages,
    }))
}

#[cfg(test)]
mod tests {
    //! Ports of the TypeScript `projectImportPaths`, `projectImportCatalog`,
    //! `codexProjectImport` and `claudeProjectImport` test cases.

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let raw = std::env::temp_dir().join(format!("saint-{label}-{}", Uuid::new_v4()));
            fs::create_dir_all(&raw).unwrap();
            let canonical = canonical_import_path(&path_string(&raw)).unwrap();
            Self(PathBuf::from(canonical))
        }

        fn join(&self, part: &str) -> String {
            path_string(&self.0.join(part))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn session(id: &str, cwd: &str, project_id: Option<&str>) -> NativeSession {
        NativeSession {
            id: id.to_string(),
            title: id.to_string(),
            cwd: cwd.to_string(),
            project_id: project_id.map(ToString::to_string),
            created_at: "2026-01-01T00:00:00.000Z".to_string(),
            updated_at: "2026-01-02T00:00:00.000Z".to_string(),
            archived: false,
        }
    }

    fn native_project(id: &str, title: &str, roots: &[&str]) -> NativeProject {
        NativeProject {
            id: id.to_string(),
            title: title.to_string(),
            roots: roots.iter().map(ToString::to_string).collect(),
        }
    }

    fn source(
        provider: &'static str,
        home: &TempDir,
        sessions: Vec<NativeSession>,
        projects: Vec<NativeProject>,
    ) -> CatalogSource {
        CatalogSource {
            provider,
            instance_id: None,
            catalog: NativeCatalog {
                source_home: home.join(provider),
                projects,
                sessions,
            },
        }
    }

    fn existing(id: &str, root: &str, title: &str) -> ExistingProject {
        ExistingProject {
            id: id.to_string(),
            title: title.to_string(),
            workspace_root: root.to_string(),
            kind: "project".to_string(),
            deleted: false,
        }
    }

    /// A Git linked worktree whose `.git` file points into `repository/.git/worktrees/test`.
    fn worktree_fixture(home: &TempDir) -> (String, String) {
        let root = home.join("repository");
        let worktree = home.join("worktree");
        let gitdir = Path::new(&root).join(".git").join("worktrees").join("test");
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::write(
            Path::new(&worktree).join(".git"),
            format!("gitdir: {}\n", path_string(&gitdir)),
        )
        .unwrap();
        (root, worktree)
    }

    fn join(base: &str, parts: &[&str]) -> String {
        let mut path = PathBuf::from(base);
        for part in parts {
            path.push(part);
        }
        path_string(&path)
    }

    fn find<'a>(projects: &'a [ResolvedProject], root: &str) -> &'a ResolvedProject {
        projects
            .iter()
            .find(|p| p.workspace_root == root)
            .unwrap_or_else(|| panic!("no project at {root}: {projects:#?}"))
    }

    fn thread_ids(project: &ResolvedProject) -> Vec<&str> {
        project
            .threads
            .iter()
            .map(|t| t.native.id.as_str())
            .collect()
    }

    // --- paths -------------------------------------------------------------------------------

    #[test]
    fn import_keys_hash_the_json_encoded_parts() {
        let expected = hex::encode(Sha256::digest(br#"["project","c:/repo"]"#));
        assert_eq!(project_import_key(&["project", "c:/repo"]), expected);
        assert_ne!(
            project_import_key(&["codex", "/home", "a"]),
            project_import_key(&["codex", "/home/a"])
        );
    }

    #[test]
    fn path_identity_normalizes_separators_case_and_roots() {
        assert_eq!(path_identity_for(r"C:\Repo\\Sub\", true), "c:/repo/sub");
        assert_eq!(path_identity_for(r"C:\", true), "c:/");
        assert_eq!(path_identity_for("C:/", true), "c:/");
        assert_eq!(
            path_identity_for(r"\\Server\Share\Dir", true),
            "//server/share/dir"
        );
        assert_eq!(path_identity_for("/Repo//Sub/", false), "/Repo/Sub");
        assert_eq!(path_identity_for("/", false), "/");
        assert_eq!(path_identity_for("   ", false), "");
    }

    #[test]
    fn extended_windows_paths_map_to_ordinary_paths() {
        assert_eq!(normalize_windows_import_path(r"\\?\C:\repo"), r"C:\repo");
        assert_eq!(
            normalize_windows_import_path(r"\\?\UNC\server\share"),
            r"\\server\share"
        );
        assert_eq!(
            normalize_windows_import_path(r"\\?\Volume{x}\repo"),
            r"\\?\Volume{x}\repo"
        );
        assert_eq!(normalize_windows_import_path("/repo"), "/repo");
    }

    #[test]
    fn containment_is_segment_aware() {
        assert!(is_within("/repo/app", "/repo"));
        assert!(is_within("/repo", "/repo/"));
        assert!(!is_within("/repository", "/repo"));
        assert!(!is_within("/repo", "/repo/app"));
        assert!(!is_within("", "/repo"));
    }

    #[test]
    fn claude_project_directory_names_match_claude_code() {
        assert_eq!(
            claude_project_dir_name(r"C:\Users\me\my repo"),
            "C--Users-me-my-repo"
        );
        assert_eq!(
            claude_project_dir_name("/home/me/app.v2"),
            "-home-me-app-v2"
        );
        // Characters outside the BMP count as two UTF-16 units, like JavaScript.
        assert_eq!(claude_project_dir_name("/a\u{1F600}"), "-a--");
        let long = format!("/{}", "a".repeat(300));
        let name = claude_project_dir_name(&long);
        assert!(name.starts_with(&format!("-{}", "a".repeat(199))));
        assert_eq!(&name[200..201], "-");
        assert!(name.len() > 201);
        assert_eq!(to_base36(0), "0");
        assert_eq!(to_base36(35), "z");
        assert_eq!(to_base36(36), "10");
    }

    // --- catalog -----------------------------------------------------------------------------

    #[test]
    fn merges_two_providers_at_one_root_and_keeps_native_identities_distinct() {
        let home = TempDir::new("catalog");
        let root = home.join("repo");
        fs::create_dir_all(&root).unwrap();
        let projects = build_project_import_catalog(
            &[
                source(
                    CODEX,
                    &home,
                    vec![session("same-id", &root, Some("codex-project"))],
                    vec![native_project("codex-project", "Native name", &[&root])],
                ),
                source(
                    CLAUDE,
                    &home,
                    vec![session("same-id", &root, Some(&root))],
                    vec![native_project(&root, "Claude", &[&root])],
                ),
            ],
            &[existing("existing", &root, "Keep my Saint title")],
        )
        .unwrap();
        assert_eq!(projects.len(), 1);
        let project = &projects[0];
        assert_eq!(project.title, "Keep my Saint title");
        assert_eq!(project.workspace_root, root);
        assert!(project.directory_exists);
        assert_eq!(project.existing_project_id.as_deref(), Some("existing"));
        assert_eq!(project.providers, vec![CLAUDE, CODEX]);
        assert_eq!(
            project.key,
            project_import_key(&["project", &path_identity(&root)])
        );
        let keys: HashSet<&str> = project.threads.iter().map(|t| t.key.as_str()).collect();
        assert_eq!(keys.len(), 2);
    }

    #[test]
    fn keeps_equal_names_in_different_folders_separate_and_includes_empty_projects() {
        let home = TempDir::new("catalog");
        let first = home.join("first");
        let second = home.join("second");
        let projects = build_project_import_catalog(
            &[source(
                CODEX,
                &home,
                vec![session("first-chat", &first, Some("first"))],
                vec![
                    native_project("first", "Same name", &[&first]),
                    native_project("second", "Same name", &[&second]),
                ],
            )],
            &[],
        )
        .unwrap();
        assert_eq!(projects.len(), 2);
        assert!(projects.iter().all(|p| !p.directory_exists));
        assert!(find(&projects, &second).threads.is_empty());
        assert_ne!(projects[0].key, projects[1].key);
    }

    #[test]
    fn keeps_a_deleted_worktrees_explicit_single_root_assignment() {
        let home = TempDir::new("catalog");
        let root = home.join("repo");
        let deleted = home.join("deleted-worktree");
        let projects = build_project_import_catalog(
            &[source(
                CODEX,
                &home,
                vec![session("old-chat", &deleted, Some("project"))],
                vec![native_project("project", "Project", &[&root])],
            )],
            &[],
        )
        .unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].workspace_root, root);
        assert_eq!(projects[0].threads[0].native.cwd, deleted);
    }

    #[test]
    fn matches_multi_root_members_through_cwd_and_worktree_origin() {
        let home = TempDir::new("catalog");
        let (root, worktree) = worktree_fixture(&home);
        let backend = join(&root, &["backend"]);
        let frontend = join(&root, &["frontend"]);
        let unknown = home.join("deleted-unmapped-worktree");
        fs::create_dir_all(join(&worktree, &["backend", "src"])).unwrap();
        let projects = build_project_import_catalog(
            &[source(
                CODEX,
                &home,
                vec![
                    session(
                        "backend-chat",
                        &join(&worktree, &["backend", "src"]),
                        Some("multi"),
                    ),
                    session("frontend-chat", &join(&frontend, &["src"]), Some("multi")),
                    session("unmatched-chat", &unknown, Some("multi")),
                ],
                vec![native_project(
                    "multi",
                    "Multi-root",
                    &[&frontend, &backend],
                )],
            )],
            &[],
        )
        .unwrap();
        assert_eq!(projects.len(), 3);
        assert_eq!(thread_ids(find(&projects, &backend)), ["backend-chat"]);
        assert_eq!(thread_ids(find(&projects, &frontend)), ["frontend-chat"]);
        assert_eq!(thread_ids(find(&projects, &unknown)), ["unmatched-chat"]);
    }

    #[test]
    fn chooses_the_most_specific_assigned_root() {
        let home = TempDir::new("catalog");
        let root = home.join("repo");
        let subproject = join(&root, &["packages", "app"]);
        let projects = build_project_import_catalog(
            &[source(
                CODEX,
                &home,
                vec![session(
                    "nested",
                    &join(&subproject, &["src"]),
                    Some("multi"),
                )],
                vec![native_project("multi", "Project", &[&root, &subproject])],
            )],
            &[],
        )
        .unwrap();
        assert_eq!(thread_ids(find(&projects, &subproject)), ["nested"]);
        assert!(find(&projects, &root).threads.is_empty());
    }

    #[test]
    fn groups_claude_hints_and_unassigned_worktree_threads_under_the_main_checkout() {
        let home = TempDir::new("catalog");
        let (root, worktree) = worktree_fixture(&home);
        let cwd = join(&worktree, &["src"]);
        fs::create_dir_all(&cwd).unwrap();
        let projects = build_project_import_catalog(
            &[
                source(
                    CLAUDE,
                    &home,
                    vec![session("claude-chat", &cwd, Some(&cwd))],
                    vec![native_project(&cwd, "src", &[&cwd])],
                ),
                source(
                    CODEX,
                    &home,
                    vec![session("codex-chat", &worktree, None)],
                    vec![],
                ),
            ],
            &[existing("main", &root, "My project")],
        )
        .unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].workspace_root, root);
        assert_eq!(projects[0].existing_project_id.as_deref(), Some("main"));
        assert_eq!(projects[0].title, "My project");
        assert_eq!(projects[0].threads.len(), 2);
        assert!(projects[0].threads.iter().any(|t| t.native.cwd == cwd));
    }

    #[test]
    fn prefers_a_saved_monorepo_subproject_and_its_worktree_equivalent() {
        let home = TempDir::new("catalog");
        let (root, worktree) = worktree_fixture(&home);
        let subproject = join(&root, &["apps", "api"]);
        let local_cwd = join(&subproject, &["src"]);
        let worktree_cwd = join(&worktree, &["apps", "api", "src"]);
        fs::create_dir_all(&local_cwd).unwrap();
        fs::create_dir_all(&worktree_cwd).unwrap();
        let projects = build_project_import_catalog(
            &[source(
                CLAUDE,
                &home,
                vec![
                    session("local", &local_cwd, None),
                    session("worktree", &worktree_cwd, None),
                ],
                vec![],
            )],
            &[
                existing("repo", &root, "Whole repository"),
                existing("api", &subproject, "API project"),
            ],
        )
        .unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].workspace_root, subproject);
        assert_eq!(projects[0].title, "API project");
        assert_eq!(projects[0].existing_project_id.as_deref(), Some("api"));
        assert_eq!(projects[0].threads.len(), 2);
    }

    #[test]
    fn ignores_broader_deleted_and_non_project_containers() {
        let home = TempDir::new("catalog");
        let (root, _) = worktree_fixture(&home);
        let cwd = join(&root, &["src"]);
        fs::create_dir_all(&cwd).unwrap();
        let mut deleted = existing("deleted", &root, "Deleted");
        deleted.deleted = true;
        let mut chat = existing("chat", &root, "Chat");
        chat.kind = "chat".to_string();
        let projects = build_project_import_catalog(
            &[source(
                CLAUDE,
                &home,
                vec![session("chat", &cwd, Some(&cwd))],
                vec![native_project(&cwd, "src", &[&cwd])],
            )],
            &[
                existing("parent", &path_string(&home.0), "Parent"),
                deleted,
                chat,
            ],
        )
        .unwrap();
        assert_eq!(projects[0].workspace_root, root);
        assert_eq!(projects[0].existing_project_id, None);
        assert_eq!(projects[0].title, "repository");
    }

    #[test]
    fn explicit_codex_roots_stay_authoritative_over_subproject_inference() {
        let home = TempDir::new("catalog");
        let root = home.join("repo");
        let subproject = join(&root, &["app"]);
        let projects = build_project_import_catalog(
            &[source(
                CODEX,
                &home,
                vec![session("chat", &subproject, Some("native"))],
                vec![native_project("native", "Native root", &[&root])],
            )],
            &[existing("app", &subproject, "App")],
        )
        .unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].workspace_root, root);
        assert_eq!(projects[0].existing_project_id, None);
    }

    #[test]
    fn explicit_codex_subproject_roots_group_claude_chats() {
        let home = TempDir::new("catalog");
        let (root, worktree) = worktree_fixture(&home);
        let subproject = join(&root, &["apps", "api"]);
        let worktree_cwd = join(&worktree, &["apps", "api", "src"]);
        fs::create_dir_all(&subproject).unwrap();
        fs::create_dir_all(&worktree_cwd).unwrap();
        // Provider order must not turn the declared subproject into a whole-repository project.
        let projects = build_project_import_catalog(
            &[
                source(
                    CLAUDE,
                    &home,
                    vec![
                        session("claude-local", &subproject, Some(&subproject)),
                        session("claude-worktree", &worktree_cwd, None),
                    ],
                    vec![],
                ),
                source(
                    CODEX,
                    &home,
                    vec![session("codex", &subproject, Some("api"))],
                    vec![native_project("api", "Backend API", &[&subproject])],
                ),
            ],
            &[],
        )
        .unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].workspace_root, subproject);
        assert_eq!(projects[0].title, "Backend API");
        assert_eq!(projects[0].existing_project_id, None);
        assert_eq!(projects[0].threads.len(), 3);
    }

    #[test]
    fn skips_invalid_paths_without_resolving_them_into_the_process_directory() {
        let home = TempDir::new("catalog");
        let projects = build_project_import_catalog(
            &[source(
                CODEX,
                &home,
                vec![
                    session("empty", "", None),
                    session("relative", "relative/path", None),
                    session("nul", "/bad\0path", None),
                ],
                vec![native_project("bad", "Bad", &["", "relative"])],
            )],
            &[],
        )
        .unwrap();
        assert!(projects.is_empty(), "{projects:#?}");
    }

    #[test]
    fn deduplicates_native_origins_within_one_scan() {
        let home = TempDir::new("catalog");
        let root = home.join("repo");
        fs::create_dir_all(Path::new(&root).join(".git")).unwrap();
        let mut chats: Vec<NativeSession> = (0..300)
            .map(|i| session(&format!("chat-{i}"), &root, None))
            .collect();
        chats.push(chats[0].clone());
        let projects = build_project_import_catalog(
            &[
                source(CODEX, &home, chats.clone(), vec![]),
                source(CODEX, &home, chats, vec![]),
            ],
            &[],
        )
        .unwrap();
        assert_eq!(projects[0].threads.len(), 300);
        let first = &projects[0].threads[0];
        assert_eq!(
            first.key,
            project_import_key(&[CODEX, &home.join(CODEX), &first.native.id])
        );
    }

    // --- Codex discovery ---------------------------------------------------------------------

    fn codex_database(home: &TempDir) -> Connection {
        let conn = Connection::open(home.0.join("state_5.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE project_roots (project_id TEXT, position INTEGER, path TEXT);
             CREATE TABLE threads (
               id TEXT PRIMARY KEY, cwd TEXT, source TEXT, created_at INTEGER, updated_at INTEGER,
               created_at_ms INTEGER, updated_at_ms INTEGER, name TEXT, title TEXT, project_id TEXT,
               archived INTEGER DEFAULT 0, thread_source TEXT
             );
             CREATE TABLE thread_spawn_edges (child_thread_id TEXT PRIMARY KEY);",
        )
        .unwrap();
        conn
    }

    fn add_codex_thread(
        conn: &Connection,
        id: &str,
        source: &str,
        project_id: Option<&str>,
        thread_source: Option<&str>,
        archived: bool,
    ) {
        conn.execute(
            "INSERT INTO threads
               (id, cwd, source, created_at, updated_at, title, project_id, thread_source, archived)
             VALUES (?1, '/missing/repository', ?2, 1700000000, 1700000100, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                id,
                source,
                format!("Thread {id}"),
                project_id,
                thread_source,
                i64::from(archived)
            ],
        )
        .unwrap();
    }

    #[test]
    fn codex_reads_project_roots_archived_history_and_original_dates() {
        let home = TempDir::new("codex");
        let conn = codex_database(&home);
        conn.execute_batch(
            "INSERT INTO projects VALUES ('multi', 'Two roots'), ('empty', 'Empty project');
             INSERT INTO project_roots VALUES ('multi', 1, '/repo/backend'),
               ('multi', 0, '/repo/frontend'), ('empty', 0, '/missing/empty');",
        )
        .unwrap();
        add_codex_thread(&conn, "chat", "vscode", Some("multi"), None, true);
        conn.execute_batch(
            "UPDATE threads SET name = 'Custom title', created_at_ms = 1700000000123,
               updated_at_ms = 1700000100456",
        )
        .unwrap();
        drop(conn);
        let catalog = discover_codex_projects(&home.0, None).unwrap();
        let mut projects = catalog.projects.clone();
        projects.sort_by(|a, b| b.id.cmp(&a.id));
        assert_eq!(
            projects,
            vec![
                native_project("multi", "Two roots", &["/repo/frontend", "/repo/backend"]),
                native_project("empty", "Empty project", &["/missing/empty"]),
            ]
        );
        assert_eq!(
            catalog.sessions,
            vec![NativeSession {
                id: "chat".into(),
                title: "Custom title".into(),
                cwd: "/missing/repository".into(),
                project_id: Some("multi".into()),
                created_at: "2023-11-14T22:13:20.123Z".into(),
                updated_at: "2023-11-14T22:15:00.456Z".into(),
                archived: true,
            }]
        );
    }

    #[test]
    fn codex_supports_older_schemas_and_legacy_only_projects() {
        let home = TempDir::new("codex");
        let conn = Connection::open(home.0.join("state_4.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE threads (id TEXT, cwd TEXT, source TEXT, created_at INTEGER,
               updated_at INTEGER, title TEXT);
             INSERT INTO threads VALUES ('old-chat', '/repo', 'cli', 1700000000, 1700000100,
               'Old chat');",
        )
        .unwrap();
        drop(conn);
        fs::write(
            home.0.join(".codex-global-state.json"),
            json!({
                "local-projects": {
                    "old": {"id": "old", "name": "Legacy", "rootPaths": ["/repo"]},
                    "empty": {"name": "Empty", "rootPaths": ["/empty"]}
                },
                "thread-project-assignments": {
                    "old-chat": {"projectKind": "local", "projectId": "old"}
                }
            })
            .to_string(),
        )
        .unwrap();
        let catalog = discover_codex_projects(&home.0, None).unwrap();
        // The catalog orders projects itself, so legacy key order is not asserted.
        let ids: HashSet<&str> = catalog.projects.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, HashSet::from(["old", "empty"]));
        let chat = &catalog.sessions[0];
        assert_eq!(chat.id, "old-chat");
        assert_eq!(chat.project_id.as_deref(), Some("old"));
        assert!(!chat.archived);
        assert_eq!(chat.created_at, "2023-11-14T22:13:20.000Z");
    }

    #[test]
    fn codex_excludes_spawned_and_guardian_internals() {
        let home = TempDir::new("codex");
        let conn = codex_database(&home);
        let spawn = json!({"subagent": {"thread_spawn": {"parent_thread_id": "root"}}}).to_string();
        let guardian = json!({"subagent": {"other": "guardian"}}).to_string();
        add_codex_thread(&conn, "root", "vscode", None, Some("user"), false);
        add_codex_thread(
            &conn,
            "created",
            "vscode",
            None,
            Some("agent_created_thread"),
            false,
        );
        add_codex_thread(
            &conn,
            "automation",
            "vscode",
            None,
            Some("automation"),
            false,
        );
        add_codex_thread(&conn, "guardian", &guardian, None, None, false);
        add_codex_thread(&conn, "child", &spawn, None, None, false);
        add_codex_thread(&conn, "classified", "vscode", None, Some("subagent"), false);
        add_codex_thread(
            &conn,
            "guardian-classified",
            "vscode",
            None,
            Some("guardian_review"),
            false,
        );
        add_codex_thread(&conn, "edge-only", "vscode", None, None, false);
        add_codex_thread(
            &conn,
            "enum-source",
            "subAgentThreadSpawn",
            None,
            None,
            false,
        );
        conn.execute_batch("INSERT INTO thread_spawn_edges VALUES ('edge-only')")
            .unwrap();
        drop(conn);
        let mut ids: Vec<String> = discover_codex_projects(&home.0, None)
            .unwrap()
            .sessions
            .into_iter()
            .map(|s| s.id)
            .collect();
        ids.sort();
        assert_eq!(ids, ["automation", "created", "root"]);
    }

    #[test]
    fn codex_absent_installation_is_an_empty_catalog_without_creating_files() {
        let home = TempDir::new("codex");
        let missing = home.0.join("missing");
        let catalog = discover_codex_projects(&missing, None).unwrap();
        assert!(catalog.projects.is_empty() && catalog.sessions.is_empty());
        assert!(!missing.exists());
    }

    // --- Claude discovery and history --------------------------------------------------------

    fn claude_transcript(config: &Path, cwd: &str, id: &str, entries: &[Value]) -> PathBuf {
        let dir = config.join("projects").join(claude_project_dir_name(cwd));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("{id}.jsonl"));
        let body: String = entries.iter().map(|e| format!("{e}\n")).collect();
        fs::write(&file, body).unwrap();
        file
    }

    fn user(id: &str, uuid: &str, cwd: &str, content: Value) -> Value {
        json!({
            "type": "user", "sessionId": id, "uuid": uuid, "parentUuid": null, "cwd": cwd,
            "timestamp": "2026-01-02T00:00:00.000Z", "message": {"role": "user", "content": content}
        })
    }

    #[test]
    fn claude_discovery_uses_sdk_titles_and_skips_sidechains() {
        let home = TempDir::new("claude");
        let work = home.join("work");
        let relocated = home.join("moved");
        let long = "x".repeat(250);
        let ids: Vec<String> = (0..5).map(|_| Uuid::new_v4().to_string()).collect();
        let command = json!("<command-name>/init</command-name>");
        claude_transcript(
            &home.0,
            &work,
            &ids[0],
            &[user(&ids[0], "a", &work, command)],
        );
        let bash = json!("<bash-input>ls -la</bash-input>");
        claude_transcript(&home.0, &work, &ids[1], &[user(&ids[1], "a", &work, bash)]);
        claude_transcript(
            &home.0,
            &work,
            &ids[2],
            &[
                user(&ids[2], "a", &work, json!([{"type": "text", "text": long}])),
                json!({"type": "custom-title", "customTitle": "Renamed", "sessionId": ids[2]}),
                json!({"type": "relocated", "sessionId": ids[2], "relocatedCwd": relocated}),
            ],
        );
        claude_transcript(
            &home.0,
            &work,
            &ids[3],
            &[
                json!({"type": "user", "isSidechain": true, "uuid": "s", "cwd": work,
                     "message": {"role": "user", "content": "agent"}}),
            ],
        );
        let wrapped = json!(format!("{long}\nmore"));
        claude_transcript(
            &home.0,
            &work,
            &ids[4],
            &[user(&ids[4], "a", &work, wrapped)],
        );
        let catalog = discover_claude_projects(&home.0).unwrap();
        let by_id: HashMap<&str, &NativeSession> = catalog
            .sessions
            .iter()
            .map(|s| (s.id.as_str(), s))
            .collect();
        assert_eq!(catalog.sessions.len(), 4, "{:#?}", catalog.sessions);
        assert_eq!(by_id[ids[0].as_str()].title, "/init");
        assert_eq!(by_id[ids[1].as_str()].title, "! ls -la");
        assert_eq!(by_id[ids[2].as_str()].title, "Renamed");
        assert_eq!(by_id[ids[2].as_str()].cwd, relocated);
        assert_eq!(
            by_id[ids[4].as_str()].title,
            format!("{}\u{2026}", "x".repeat(200))
        );
        assert_eq!(
            by_id[ids[0].as_str()].created_at,
            "2026-01-02T00:00:00.000Z"
        );
        let roots: HashSet<&str> = catalog.projects.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(roots, HashSet::from([work.as_str(), relocated.as_str()]));
    }

    fn chain_entries(id: &str, count: usize, cwd: &str) -> Vec<Value> {
        (0..count)
            .map(|i| {
                let role = if i % 2 == 0 { "user" } else { "assistant" };
                let parent = if i == 0 {
                    Value::Null
                } else {
                    json!(format!("m{}", i - 1))
                };
                json!({
                    "type": role, "sessionId": id, "uuid": format!("m{i}"), "parentUuid": parent,
                    "cwd": cwd, "timestamp": format!("2026-01-02T00:00:{:02}.000Z", i % 60),
                    "message": {
                        "role": role, "stop_reason": "end_turn",
                        "content": [{"type": "text", "text": format!("msg {i}")}]
                    }
                })
            })
            .collect()
    }

    #[test]
    fn claude_history_pages_follow_the_selected_chain() {
        let home = TempDir::new("claude");
        let work = home.join("work");
        let id = Uuid::new_v4().to_string();
        let mut entries = chain_entries(&id, 25, &work);
        // An abandoned branch, a sidechain and meta records are not history.
        entries.insert(
            3,
            json!({"type": "assistant", "uuid": "dead", "parentUuid": "m1",
                   "message": {"content": "abandoned"}}),
        );
        entries.push(json!({"type": "user", "uuid": "side", "parentUuid": "m24",
            "isSidechain": true, "message": {"content": "side"}}));
        let path = claude_transcript(&home.0, &work, &id, &entries);
        let chain = read_claude_message_chain(&path).unwrap();
        assert_eq!(chain.len(), 25);
        assert!(chain.iter().all(|m| m.uuid != "dead" && m.uuid != "side"));

        let (newest, cursor) = select_claude_history_page(&chain, None).unwrap();
        assert_eq!(newest.len(), HISTORY_PAGE_MESSAGES);
        assert_eq!(newest[0].uuid, "m5");
        assert_eq!(cursor.as_deref(), Some("m5"));
        let (older, cursor) = select_claude_history_page(&chain, Some("m5")).unwrap();
        assert_eq!(
            older.iter().map(|m| m.uuid.as_str()).collect::<Vec<_>>(),
            ["m0", "m1", "m2", "m3", "m4"]
        );
        assert_eq!(cursor, None);
        assert!(select_claude_history_page(&chain, Some("gone"))
            .unwrap_err()
            .contains("no longer available"));

        let page = read_claude_history_page(
            &home.0,
            &id,
            "thread",
            "2026-02-01T00:00:00.000Z",
            Some("m5"),
            Some("2026-01-02T00:00:02.000Z"),
        )
        .unwrap();
        assert_eq!(page.messages[0].message_id, "import:thread:claude:m0");
        assert_eq!(page.messages[0].text, "msg 0");
        // Older pages are clamped strictly before the already imported page.
        assert!(page
            .messages
            .iter()
            .all(|m| m.created_at.as_str() < "2026-01-02T00:00:02.000Z"));
        assert!(page
            .messages
            .windows(2)
            .all(|w| w[0].created_at < w[1].created_at));
    }

    #[test]
    fn imported_message_times_are_distinct_and_increasing() {
        let pending = |id: &str, created: Option<i64>| PendingMessage {
            message_id: id.to_string(),
            role: "user",
            text: id.to_string(),
            created_at: created,
            updated_at: None,
        };
        let base = parse_iso_millis("2026-01-01T00:00:00.000Z").unwrap();
        let messages = finalize_imported_messages(
            vec![
                pending("a", None),
                pending("b", Some(base)),
                pending("c", Some(base)),
                pending("d", Some(base - 5000)),
            ],
            "2026-03-01T00:00:00.000Z",
        );
        let times: Vec<i64> = messages
            .iter()
            .map(|m| parse_iso_millis(&m.created_at).unwrap())
            .collect();
        assert_eq!(times, [base - 1, base, base + 1, base + 2]);
        let undated =
            finalize_imported_messages(vec![pending("x", None)], "2026-03-01T00:00:00.000Z");
        assert_eq!(undated[0].created_at, "2026-03-01T00:00:00.000Z");
    }

    // --- RPC flow ----------------------------------------------------------------------------

    fn claude_state(home: &TempDir) -> Arc<AppState> {
        let mut state = AppState::with_db(None, Some(home.0.join("test.sqlite")));
        let config = Arc::make_mut(&mut state.config);
        config.home_dir = home.0.clone();
        config.settings_path = home.0.join("settings.json");
        fs::write(
            &config.settings_path,
            json!({"providers": {"claudeAgent": {"homePath": home.join("claude")}}}).to_string(),
        )
        .unwrap();
        Arc::new(state)
    }

    #[tokio::test]
    async fn links_a_project_without_a_thread_and_guards_pending_imports() {
        let home = TempDir::new("import-link");
        let work = home.join("workspace");
        fs::create_dir_all(&work).unwrap();
        let id = Uuid::new_v4().to_string();
        claude_transcript(
            &home.0.join("claude"),
            &work,
            &id,
            &chain_entries(&id, 2, &work),
        );
        let state = claude_state(&home);
        let preview = list_project_imports(state.clone(), json!({"providers": [CLAUDE]}), None)
            .await
            .unwrap();
        let project = &preview["projects"][0];
        assert_eq!(project["workspaceRoot"], work.as_str(), "{preview}");
        assert_eq!(project["threads"][0]["alreadyImported"], false);
        let request = json!({"projectKey": project["key"], "threadKey": null});
        let linked = import_project(state.clone(), request.clone(), None)
            .await
            .unwrap();
        assert_eq!(linked["status"], "project-linked");
        assert_eq!(linked["threadId"], Value::Null);
        let again = import_project(state.clone(), request, None).await.unwrap();
        assert_eq!(again["projectId"], linked["projectId"]);
        assert!(import_project(
            state.clone(),
            json!({"projectKey": project["key"], "threadKey": "unknown"}),
            None
        )
        .await
        .is_err());

        // A reserved but unfinished import blocks turns until it completes.
        let thread_id = Uuid::new_v4().to_string();
        with_db(&state, |db| {
            reserve_origin(
                db.connection(),
                &Origin {
                    source_key: "pending-key".into(),
                    provider: CLAUDE.into(),
                    source_home: home.join("claude"),
                    external_id: id.clone(),
                    project_id: linked["projectId"].as_str().unwrap().into(),
                    thread_id: thread_id.clone(),
                    status: "pending".into(),
                    created_at: now_iso(),
                },
                None,
            )
            .map_err(sql_error)
        })
        .unwrap();
        assert!(is_import_pending(&state, &thread_id).unwrap());
        with_db(&state, |db| {
            complete_origin(db.connection(), "pending-key").map_err(sql_error)
        })
        .unwrap();
        assert!(!is_import_pending(&state, &thread_id).unwrap());
        assert!(!is_import_pending(&state, "never-imported").unwrap());
    }

    #[tokio::test]
    async fn imported_thread_history_cursors_are_validated() {
        let home = TempDir::new("import-history");
        let work = home.join("workspace");
        fs::create_dir_all(&work).unwrap();
        let id = Uuid::new_v4().to_string();
        claude_transcript(
            &home.0.join("claude"),
            &work,
            &id,
            &chain_entries(&id, 24, &work),
        );
        let state = claude_state(&home);
        let preview = list_project_imports(state.clone(), json!({"providers": [CLAUDE]}), None)
            .await
            .unwrap();
        let project = &preview["projects"][0];
        let request =
            json!({"projectKey": project["key"], "threadKey": project["threads"][0]["key"]});
        let imported = import_project(state.clone(), request.clone(), None)
            .await
            .unwrap();
        assert_eq!(imported["status"], "imported");
        let thread = imported["threadId"].as_str().unwrap().to_string();
        let repeat = import_project(state.clone(), request, None).await.unwrap();
        assert_eq!(repeat["status"], "already-present");
        assert_eq!(repeat["threadId"], thread.as_str());

        let thread_json = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .get_thread_json(&thread)
            .unwrap()
            .unwrap();
        assert_eq!(thread_json["isProjectImport"], true);
        assert_eq!(thread_json["messages"].as_array().unwrap().len(), 20);

        let first = load_project_import_history(state.clone(), json!({"threadId": thread}))
            .await
            .unwrap();
        assert_eq!(first["messages"], json!([]));
        assert_eq!(first["nextCursor"], "1");
        let older =
            load_project_import_history(state.clone(), json!({"threadId": thread, "cursor": "1"}))
                .await
                .unwrap();
        let texts: Vec<&str> = older["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, ["msg 0", "msg 1", "msg 2", "msg 3"]);
        assert_eq!(older["nextCursor"], Value::Null);
        // Retrying a cursor returns the same cached page.
        let retry =
            load_project_import_history(state.clone(), json!({"threadId": thread, "cursor": "1"}))
                .await
                .unwrap();
        assert_eq!(retry, older);
        for bad in ["0", "01", "x"] {
            assert!(load_project_import_history(
                state.clone(),
                json!({"threadId": thread, "cursor": bad}),
            )
            .await
            .is_err());
        }
        assert!(
            load_project_import_history(state.clone(), json!({"threadId": "missing"}))
                .await
                .is_err()
        );
    }
}
