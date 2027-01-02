//! Per-client isolation on a server shared by several remote desktops.
//!
//! A server started with `SAINT_CLIENT_SCOPED=1` serves every desktop of one remote account.
//! Each WebSocket names its desktop (`?client=<id>`). Projects and spaces record the id they
//! were created under (`owner_client_id`); a thread belongs to its project's owner. A scoped
//! connection sees and changes only its own client's data, and RPCs that read, write or run
//! git on a folder must name a folder this client owns. Data with no owner (created before
//! scoping) is hidden from every client.
//!
//! An unscoped server (the normal desktop case) never reaches these checks: callers gate on
//! [`ownership_scope`], which is `None` unless the server is client-scoped.
//!
//! Ported from the TypeScript server's `clientScope.ts`, `orchestration/clientOwnership.ts`
//! and `clientPathAccess.ts`.

use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::{LazyLock, Mutex},
};

use saint_sqlite::repo_client_ownership::{OwnedProjectRow, OwnedSpaceRow, OwnedThreadRow};
use serde_json::Value;

use crate::{rpc_ws::RpcError, AppState};

/// Refusal for a folder outside the calling client's roots.
pub const FOLDER_DENIED: &str = "That folder does not belong to this computer.";
/// Refusal for a project, space or thread owned by another client.
pub const ITEM_DENIED: &str = "That item does not belong to this computer.";
/// Refusal for server-wide actions a shared client may not take.
pub const OWNER_ONLY: &str = "This is only available to the server's owner.";

const MAX_SYMLINK_DEPTH: usize = 32;
/// Scratch workspaces live under the temp folder by this name (`threadWorkspace.ts`).
pub(crate) const SCRATCH_WORKSPACES_DIRNAME: &str = "saint-codex-workspaces";

/// The client a request acts for when the server is client-scoped, else `None` (sees
/// everything). The WebSocket layer can carry a session id or header as its client key on
/// an unscoped server too; that key must not turn on ownership checks.
pub fn ownership_scope(state: &AppState, client_scope: Option<&str>) -> Option<String> {
    if !state.config.client_scoped {
        return None;
    }
    client_scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

/// The desktop that owns a thread, on a server that serves desktops elsewhere.
pub(crate) fn desktop_of_thread(state: &AppState, thread_id: &str) -> Option<String> {
    if !state.config.client_scoped {
        return None;
    }
    ClientReadModel::load(state)
        .thread_owner(thread_id)
        .flatten()
        .map(str::to_string)
}
pub fn folder_denied() -> RpcError {
    RpcError::new(FOLDER_DENIED)
}

pub fn item_denied() -> RpcError {
    RpcError::new(ITEM_DENIED)
}

// ---------------------------------------------------------------------------
// Read model
// ---------------------------------------------------------------------------

/// The projects, spaces and threads the ownership checks read (live rows only).
#[derive(Debug, Clone, Default)]
pub struct ClientReadModel {
    pub projects: Vec<OwnedProjectRow>,
    pub spaces: Vec<OwnedSpaceRow>,
    pub threads: Vec<OwnedThreadRow>,
}

impl ClientReadModel {
    /// Reads the current model. No database (or a failed read) is an empty model, so every
    /// owned-item check fails closed.
    pub fn load(state: &AppState) -> Self {
        let Some(db) = state.db.as_ref() else {
            return Self::default();
        };
        let Ok(guard) = db.lock() else {
            return Self::default();
        };
        Self {
            projects: guard.list_owned_project_rows().unwrap_or_default(),
            spaces: guard.list_owned_space_rows().unwrap_or_default(),
            threads: guard.list_owned_thread_rows().unwrap_or_default(),
        }
    }

    /// `None` when the project does not exist; `Some(None)` when it is unowned.
    pub fn project_owner(&self, project_id: &str) -> Option<Option<&str>> {
        self.projects
            .iter()
            .find(|p| p.id == project_id)
            .map(|p| p.owner_client_id.as_deref())
    }

    /// A thread belongs to its project's owner; `None` when either does not exist.
    pub fn thread_owner(&self, thread_id: &str) -> Option<Option<&str>> {
        let thread = self.threads.iter().find(|t| t.id == thread_id)?;
        self.project_owner(&thread.project_id)
    }

    pub fn space_owner(&self, space_id: &str) -> Option<Option<&str>> {
        self.spaces
            .iter()
            .find(|s| s.id == space_id)
            .map(|s| s.owner_client_id.as_deref())
    }

    pub fn owns_project(&self, scope: &str, project_id: &str) -> bool {
        self.project_owner(project_id) == Some(Some(scope))
    }

    pub fn owns_thread(&self, scope: &str, thread_id: &str) -> bool {
        self.thread_owner(thread_id) == Some(Some(scope))
    }
}

fn thread_paths(thread: &OwnedThreadRow) -> impl Iterator<Item = &str> {
    [
        thread.worktree_path.as_deref(),
        thread.working_directory.as_deref(),
        thread.associated_worktree_path.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|p| !p.is_empty())
}

// ---------------------------------------------------------------------------
// Command, snapshot and event ownership (clientOwnership.ts)
// ---------------------------------------------------------------------------

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// Owners of every thread, project and space a command names that already exists.
pub fn command_target_owners<'a>(
    command: &Value,
    model: &'a ClientReadModel,
) -> Vec<Option<&'a str>> {
    let mut found = Vec::new();
    if let Some(id) = str_field(command, "threadId") {
        found.extend(model.thread_owner(id));
    }
    if let Some(id) = str_field(command, "projectId") {
        found.extend(model.project_owner(id));
    }
    if let Some(id) = str_field(command, "spaceId") {
        found.extend(model.space_owner(id));
    }
    for id in command
        .get("projectIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        found.extend(model.project_owner(id));
    }
    // `space.reorder` names every space it orders; the TypeScript decider held the reorder
    // to the creator's own spaces, which here means each named space must be its own.
    for id in command
        .get("orderedSpaceIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        found.extend(model.space_owner(id));
    }
    // `forkSourceThreadId` is a Rust-side alias of `sourceThreadId` on `thread.fork.create`.
    for key in [
        "parentThreadId",
        "sourceThreadId",
        "sidechatSourceThreadId",
        "forkSourceThreadId",
    ] {
        if let Some(id) = str_field(command, key) {
            found.extend(model.thread_owner(id));
        }
    }
    found
}

/// Whether `scope` may run `command`: everything it names must belong to that client.
pub fn client_may_run_command(scope: &str, command: &Value, model: &ClientReadModel) -> bool {
    command_target_owners(command, model)
        .into_iter()
        .all(|owner| owner == Some(scope))
}

/// Folder fields a command can record on a thread. A recorded folder becomes one of the
/// client's roots, so it must already be a folder the client may use (stricter than the
/// TypeScript server, which did not check these).
const COMMAND_PATH_FIELDS: &[&str] =
    &["worktreePath", "associatedWorktreePath", "workingDirectory"];

/// Whether every folder `command` would record on a thread is one `scope` may use.
pub fn client_may_record_command_paths(
    state: &AppState,
    scope: &str,
    command: &Value,
    model: &ClientReadModel,
) -> bool {
    if let Some(folders) = command.get("additionalFolders").and_then(Value::as_array) {
        if !folders.iter().all(|folder| {
            folder.as_str().is_some_and(|path| {
                client_may_use_path(model, scope, &state.config.worktrees_dir, path)
            })
        }) {
            return false;
        }
    }
    COMMAND_PATH_FIELDS.iter().all(|field| {
        match command
            .get(*field)
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
        {
            None => true,
            Some(path) => client_may_use_path(model, scope, &state.config.worktrees_dir, path),
        }
    })
}

/// Narrows a full or shell snapshot to one client's projects, spaces and their threads.
pub fn scope_snapshot_to_client(mut snapshot: Value, scope: &str) -> Value {
    let owned = |entry: &Value| entry.get("ownerClientId").and_then(Value::as_str) == Some(scope);
    let mut project_ids = HashSet::new();
    if let Some(projects) = snapshot.get_mut("projects").and_then(Value::as_array_mut) {
        projects.retain(owned);
        project_ids.extend(
            projects
                .iter()
                .filter_map(|p| p.get("id").and_then(Value::as_str))
                .map(ToString::to_string),
        );
    }
    if let Some(spaces) = snapshot.get_mut("spaces").and_then(Value::as_array_mut) {
        spaces.retain(owned);
    }
    if let Some(threads) = snapshot.get_mut("threads").and_then(Value::as_array_mut) {
        threads.retain(|t| {
            t.get("projectId")
                .and_then(Value::as_str)
                .is_some_and(|pid| project_ids.contains(pid))
        });
    }
    snapshot
}

/// A stateful filter for one domain-event stream: keeps events of the client's own projects,
/// spaces and threads. It learns owners as creations pass by, so it needs the stream's events
/// in order and a read model read after the stream was subscribed.
pub struct ClientEventFilter {
    scope: String,
    owners: HashMap<String, Option<String>>,
    project_owners: HashMap<String, Option<String>>,
}

impl ClientEventFilter {
    pub fn new(model: &ClientReadModel, scope: &str) -> Self {
        let mut owners = HashMap::new();
        let mut project_owners = HashMap::new();
        for space in &model.spaces {
            owners.insert(space.id.clone(), space.owner_client_id.clone());
        }
        for project in &model.projects {
            project_owners.insert(project.id.clone(), project.owner_client_id.clone());
            owners.insert(project.id.clone(), project.owner_client_id.clone());
        }
        for thread in &model.threads {
            owners.insert(
                thread.id.clone(),
                project_owners.get(&thread.project_id).cloned().flatten(),
            );
        }
        Self {
            scope: scope.to_string(),
            owners,
            project_owners,
        }
    }

    /// Whether `event` (an orchestration event envelope) belongs to this client.
    pub fn keep(&mut self, event: &Value) -> bool {
        let Some(id) = str_field(event, "aggregateId") else {
            return false;
        };
        let kind = str_field(event, "aggregateKind").unwrap_or("");
        let payload = event.get("payload").unwrap_or(&Value::Null);
        if !self.owners.contains_key(id) {
            if kind == "thread" {
                if let Some(pid) = str_field(payload, "projectId") {
                    let owner = self.project_owners.get(pid).cloned().flatten();
                    self.owners.insert(id.to_string(), owner);
                }
            } else {
                let owner = str_field(payload, "ownerClientId").map(ToString::to_string);
                self.owners.insert(id.to_string(), owner.clone());
                if kind == "project" {
                    self.project_owners.insert(id.to_string(), owner);
                }
            }
        }
        // An aggregate whose creation was never seen (purged) has no known owner: hidden.
        matches!(self.owners.get(id), Some(Some(owner)) if *owner == self.scope)
    }
}

/// The shell stream's counterpart of [`ClientEventFilter`]: the Rust server emits shell
/// items (`project-upserted`, `thread-removed`, ...) next to domain events, so they are
/// filtered on their own shape. Returns the item to send, or `None` to drop it.
pub struct ClientShellFilter {
    scope: String,
    owners: HashMap<String, Option<String>>,
    project_owners: HashMap<String, Option<String>>,
}

impl ClientShellFilter {
    pub fn new(model: &ClientReadModel, scope: &str) -> Self {
        let mut owners = HashMap::new();
        let mut project_owners = HashMap::new();
        for space in &model.spaces {
            owners.insert(format!("space:{}", space.id), space.owner_client_id.clone());
        }
        for project in &model.projects {
            project_owners.insert(project.id.clone(), project.owner_client_id.clone());
        }
        for thread in &model.threads {
            owners.insert(
                format!("thread:{}", thread.id),
                project_owners.get(&thread.project_id).cloned().flatten(),
            );
        }
        Self {
            scope: scope.to_string(),
            owners,
            project_owners,
        }
    }

    fn is_mine(owner: Option<&Option<String>>, scope: &str) -> bool {
        matches!(owner, Some(Some(o)) if o == scope)
    }

    pub fn filter(&mut self, mut item: Value) -> Option<Value> {
        let scope = self.scope.clone();
        match str_field(&item, "kind")? {
            "project-upserted" => {
                let project = item.get("project")?;
                let id = str_field(project, "id")?.to_string();
                let owner = str_field(project, "ownerClientId").map(ToString::to_string);
                self.project_owners.insert(id, owner.clone());
                (owner.as_deref() == Some(scope.as_str())).then_some(item)
            }
            "project-removed" => {
                let id = str_field(&item, "projectId")?;
                Self::is_mine(self.project_owners.get(id), &scope).then_some(item)
            }
            "space-upserted" => {
                let space = item.get("space")?;
                let id = str_field(space, "id")?;
                let owner = str_field(space, "ownerClientId").map(ToString::to_string);
                self.owners.insert(format!("space:{id}"), owner.clone());
                (owner.as_deref() == Some(scope.as_str())).then_some(item)
            }
            "space-removed" => {
                let id = str_field(&item, "spaceId")?;
                Self::is_mine(self.owners.get(&format!("space:{id}")), &scope).then_some(item)
            }
            "space-order-updated" => {
                let owners = &self.owners;
                let ordered = item.get_mut("orderedSpaceIds")?.as_array_mut()?;
                ordered.retain(|id| {
                    id.as_str()
                        .is_some_and(|id| Self::is_mine(owners.get(&format!("space:{id}")), &scope))
                });
                (!ordered.is_empty()).then_some(item)
            }
            "thread-upserted" => {
                let thread = item.get("thread")?;
                let id = str_field(thread, "id")?;
                let owner = str_field(thread, "projectId")
                    .and_then(|pid| self.project_owners.get(pid).cloned())
                    .flatten();
                self.owners.insert(format!("thread:{id}"), owner.clone());
                (owner.as_deref() == Some(scope.as_str())).then_some(item)
            }
            "thread-removed" => {
                let id = str_field(&item, "threadId")?;
                Self::is_mine(self.owners.get(&format!("thread:{id}")), &scope).then_some(item)
            }
            // Unknown shell items carry no owner a scoped client could be shown.
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Paths (clientPathAccess.ts)
// ---------------------------------------------------------------------------

fn case_fold(value: &str) -> String {
    if cfg!(windows) {
        value.to_lowercase()
    } else {
        value.to_string()
    }
}

/// Strips Windows verbatim prefixes (`\\?\C:\x` → `C:\x`, `\\?\UNC\s\x` → `\\s\x`) that
/// `std::fs::canonicalize` returns, so canonical and user-supplied paths compare alike.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    if !cfg!(windows) {
        return path;
    }
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path
}

/// `path.resolve`: absolute, with `.` and `..` folded away (no filesystem access).
fn lexical_resolve(target: &Path) -> PathBuf {
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(target)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(crate) fn real_path(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok().map(strip_verbatim)
}

/// Resolves symlinks (including dangling symlinks) through the longest existing ancestor, so
/// containment checks cannot be bypassed by an in-root symlink pointing outside a client's
/// roots while synthetic non-existent paths still normalize cleanly.
pub fn canonicalize_path(target: &Path) -> PathBuf {
    canonicalize_path_at(target, 0)
}

fn canonicalize_path_at(target: &Path, depth: usize) -> PathBuf {
    let resolved = lexical_resolve(target);
    if depth >= MAX_SYMLINK_DEPTH {
        return resolved;
    }
    if let Some(real) = real_path(&resolved) {
        return real;
    }
    // Walk up until an existing ancestor (or dangling symlink) is found.
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = resolved.clone();
    loop {
        let base = match std::fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                std::fs::read_link(&cursor).ok().map(|link| {
                    let parent = cursor.parent().unwrap_or(&cursor);
                    canonicalize_path_at(&lexical_resolve(&parent.join(link)), depth + 1)
                })
            }
            Ok(_) => real_path(&cursor),
            Err(_) => None,
        };
        if let Some(mut base) = base {
            for part in suffix.iter().rev() {
                base.push(part);
            }
            return base;
        }
        let Some(parent) = cursor.parent().map(Path::to_path_buf) else {
            return resolved;
        };
        if parent == cursor {
            return resolved;
        }
        if let Some(name) = cursor.file_name() {
            suffix.push(name.to_os_string());
        }
        cursor = parent;
    }
}

fn folded_components(path: &Path) -> Vec<String> {
    lexical_resolve(path)
        .components()
        .map(|c| case_fold(&c.as_os_str().to_string_lossy()))
        .collect()
}

/// Whether `candidate` is `root` or lies below it (separator-aware, so `/a/bc` is not under
/// `/a/b`; case-folded on Windows).
pub fn is_path_within(root: &Path, candidate: &Path) -> bool {
    let root = folded_components(root);
    let candidate = folded_components(candidate);
    candidate.len() >= root.len() && candidate[..root.len()] == root[..]
}

fn within_either(a: &Path, b: &Path) -> bool {
    is_path_within(a, b) || is_path_within(b, a)
}

/// Symlink-aware containment check.
pub fn is_real_path_within(root: &Path, candidate: &Path) -> bool {
    is_path_within(&canonicalize_path(root), &canonicalize_path(candidate))
}

/// Project folders and thread worktrees owned by `scope`.
pub fn client_roots(model: &ClientReadModel, scope: &str) -> Vec<String> {
    let mut roots = Vec::new();
    let mut owned = HashSet::new();
    for project in &model.projects {
        if project.owner_client_id.as_deref() != Some(scope) {
            continue;
        }
        owned.insert(project.id.as_str());
        roots.push(project.workspace_root.clone());
        roots.extend(project.additional_folders.iter().cloned());
    }
    for thread in &model.threads {
        if owned.contains(thread.project_id.as_str()) {
            roots.extend(thread_paths(thread).map(ToString::to_string));
        }
    }
    roots
}

/// Active project folders and thread worktrees owned by clients other than `scope`.
pub fn other_clients_roots(model: &ClientReadModel, scope: &str) -> Vec<String> {
    let mut roots = Vec::new();
    let mut others = HashSet::new();
    for project in &model.projects {
        match project.owner_client_id.as_deref() {
            None => continue,
            Some(owner) if owner == scope => continue,
            Some(_) => {}
        }
        others.insert(project.id.as_str());
        roots.push(project.workspace_root.clone());
        roots.extend(project.additional_folders.iter().cloned());
    }
    for thread in &model.threads {
        if others.contains(thread.project_id.as_str()) {
            roots.extend(thread_paths(thread).map(ToString::to_string));
        }
    }
    roots
}

/// Worktrees this server created, by creating client, until a thread claims them.
/// Entries live until restart (one short string per worktree created), like the TS server.
static RESERVED_WORKTREES: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Remembers that `scope` created the worktree at `path`.
pub fn reserve_worktree(path: &str, scope: &str) {
    if path.is_empty() {
        return;
    }
    if let Ok(mut reserved) = RESERVED_WORKTREES.lock() {
        reserved.insert(path.to_string(), scope.to_string());
    }
}

/// Records the worktree a `git.createWorktree`-shaped result names (`worktree.path`).
pub fn reserve_created_worktree(result: &Value, scope: &str) {
    if let Some(path) = result.pointer("/worktree/path").and_then(Value::as_str) {
        reserve_worktree(path, scope);
    }
}

fn reserved_by_others(scope: &str) -> Vec<String> {
    RESERVED_WORKTREES
        .lock()
        .map(|reserved| {
            reserved
                .iter()
                .filter(|(_, creator)| creator.as_str() != scope)
                .map(|(path, _)| path.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `scope` may read, write or run git at `candidate` (symlink-aware).
///
/// Allowed: inside one of its project folders or its threads' worktrees, or inside a worktree
/// the server just created in the shared worktrees folder that no thread (and no other
/// client's creation) claims yet. Git runs on a fresh worktree before a thread records it.
pub fn client_may_use_path(
    model: &ClientReadModel,
    scope: &str,
    worktrees_dir: &Path,
    candidate: &str,
) -> bool {
    let candidate = Path::new(candidate);
    if !candidate.is_absolute() {
        return false;
    }
    let canonical = canonicalize_path(candidate);
    if client_roots(model, scope)
        .iter()
        .any(|root| is_path_within(&canonicalize_path(Path::new(root)), &canonical))
    {
        return true;
    }
    let worktrees = canonicalize_path(worktrees_dir);
    if !is_path_within(&worktrees, &canonical) || is_path_within(&canonical, &worktrees) {
        return false;
    }
    if reserved_by_others(scope)
        .iter()
        .any(|path| within_either(&canonicalize_path(Path::new(path)), &canonical))
    {
        return false;
    }
    !model.threads.iter().any(|thread| {
        thread_paths(thread)
            .any(|path| within_either(&canonicalize_path(Path::new(path)), &canonical))
    })
}

/// True when `candidate` resolves inside another client's project or worktree.
pub fn is_owned_by_another_client(model: &ClientReadModel, scope: &str, candidate: &str) -> bool {
    let candidate = Path::new(candidate);
    if !candidate.is_absolute() {
        return false;
    }
    let canonical = canonicalize_path(candidate);
    other_clients_roots(model, scope)
        .iter()
        .chain(reserved_by_others(scope).iter())
        .any(|root| is_path_within(&canonicalize_path(Path::new(root)), &canonical))
}

/// Whether `scope` may download a file or folder archive at `candidate`: everything
/// [`client_may_use_path`] permits, plus browsed paths outside the client's roots as long as
/// `candidate` is neither inside nor an ancestor of another client's project or worktree.
pub fn client_may_download_path(
    model: &ClientReadModel,
    scope: &str,
    worktrees_dir: &Path,
    candidate: &str,
) -> bool {
    if !Path::new(candidate).is_absolute() {
        return false;
    }
    if client_may_use_path(model, scope, worktrees_dir, candidate) {
        return true;
    }
    let canonical = canonicalize_path(Path::new(candidate));
    !other_clients_roots(model, scope)
        .iter()
        .chain(reserved_by_others(scope).iter())
        .any(|root| within_either(&canonicalize_path(Path::new(root)), &canonical))
}

pub(crate) fn temporary_directory_roots() -> Vec<PathBuf> {
    let mut candidates = vec![std::env::temp_dir()];
    if let Some(tmp) = std::env::var_os("TMPDIR").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(tmp));
    }
    if cfg!(target_os = "macos") {
        candidates.push(PathBuf::from("/tmp"));
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    for root in candidates.iter().filter_map(|c| real_path(c)) {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

/// Where Codex keeps the images it makes, and Saint the proofs an agent embeds in chat.
pub(crate) fn codex_generated_images_root(home_dir: &Path) -> PathBuf {
    let home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir.join(".codex"));
    home.join("generated_images")
}

pub(crate) fn is_supported_local_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|ext| {
            matches!(
                ext.as_str(),
                "png"
                    | "jpg"
                    | "jpeg"
                    | "gif"
                    | "webp"
                    | "bmp"
                    | "avif"
                    | "svg"
                    | "ico"
                    | "heic"
                    | "heif"
                    | "tiff"
            )
        })
}

/// The Antigravity CLI brain folder, only when it really lives inside the Gemini config
/// folder (a symlinked brain must not allowlist an unrelated directory).
pub(crate) fn antigravity_brain_image_roots(home_dir: &Path) -> Vec<PathBuf> {
    let config_root = std::env::var("GEMINI_CONFIG_DIR")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir.join(".gemini"));
    match (
        real_path(&config_root),
        real_path(&config_root.join("antigravity-cli").join("brain")),
    ) {
        (Some(config), Some(brain)) if is_path_within(&config, &brain) => vec![brain],
        _ => Vec::new(),
    }
}

pub(crate) fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut current = lexical_resolve(start);
    loop {
        if current.join(".git").exists() {
            return Some(current);
        }
        let parent = current.parent()?.to_path_buf();
        if parent == current {
            return None;
        }
        current = parent;
    }
}

/// Whether `scope` may create a read-only local preview grant for `candidate`: everything
/// [`client_may_use_path`] permits, plus server temp folders, scratch workspaces, generated
/// image folders and the enclosing git root of one of this client's own projects, while still
/// refusing any folder owned by another client.
pub fn client_may_create_preview_grant(
    model: &ClientReadModel,
    scope: &str,
    worktrees_dir: &Path,
    home_dir: &Path,
    candidate: &str,
) -> bool {
    let normalized = crate::http_native::normalize_local_preview_path(candidate.trim());
    if client_may_use_path(model, scope, worktrees_dir, &normalized) {
        return true;
    }
    if !Path::new(&normalized).is_absolute() {
        return false;
    }
    if is_owned_by_another_client(model, scope, &normalized) {
        return false;
    }
    let canonical = canonicalize_path(Path::new(&normalized));
    let temp_roots = temporary_directory_roots();
    let mut preview_roots: Vec<PathBuf> = temp_roots.clone();
    preview_roots.extend(
        temp_roots
            .iter()
            .map(|root| root.join(SCRATCH_WORKSPACES_DIRNAME)),
    );
    preview_roots.push(codex_generated_images_root(home_dir));
    if is_supported_local_image_path(&canonical) {
        preview_roots.extend(antigravity_brain_image_roots(home_dir));
    }
    if preview_roots
        .iter()
        .any(|root| is_path_within(&canonicalize_path(root), &canonical))
    {
        return true;
    }
    // Monorepo subfolder projects may preview files (screenshots, docs) at their own git root.
    model
        .projects
        .iter()
        .filter(|p| p.owner_client_id.as_deref() == Some(scope))
        .filter_map(|p| find_git_root(Path::new(&p.workspace_root)))
        .any(|git_root| is_path_within(&canonicalize_path(&git_root), &canonical))
}

/// RPCs held to the client's roots, and the input fields that name a path. Left out on
/// purpose: `projects.listDirectories`, `projects.searchLocalEntries`, `git.init` and
/// `projects.provisionFromGitHub` run on folders that are not a project yet (add-project
/// flow). Rust-only aliases the handlers also read are listed too (`git.handoffThread` reads
/// `associatedWorktreePath`).
pub fn client_path_fields(method: &str) -> &'static [&'static str] {
    const CWD: &[&str] = &["cwd"];
    match method {
        "projects.searchEntries"
        | "projects.searchContent"
        | "projects.prewarmSearchIndex"
        | "projects.discoverScripts"
        | "projects.readFile"
        | "projects.subscribeFileChange"
        | "projects.subscribeWorkspaceChange"
        | "projects.resolveWorkspaceFileReferences"
        | "projects.resolveOutOfRootFileReference"
        | "projects.writeFile"
        | "projects.createEntry"
        | "projects.deleteEntry"
        | "projects.moveEntry"
        | "projects.renameEntry"
        | "projects.runDevServer"
        | "terminal.open"
        | "editor.debug.start"
        | "editor.intelligence"
        | "git.pull"
        | "git.githubRepository"
        | "git.status"
        | "git.readWorkingTreeDiff"
        | "git.blameLine"
        | "git.readFileAtRev"
        | "git.workingTreeDiffStats"
        | "git.summarizeDiff"
        | "git.runStackedAction"
        | "git.listBranches"
        | "git.listRecentCommits"
        | "git.createBranch"
        | "git.checkout"
        | "git.stashAndCheckout"
        | "git.stashDrop"
        | "git.stashInfo"
        | "git.removeIndexLock"
        | "git.stageFiles"
        | "git.unstageFiles"
        | "git.resolvePullRequest"
        | "git.pullRequestSnapshot"
        | "git.preparePullRequestThread" => CWD,
        "shell.openInEditor" => CWD,
        "projects.createLocalFilePreviewGrant" | "projects.createHtmlPreviewGrant" => &["path"],
        "git.createWorktree" | "git.removeWorktree" => &["cwd", "path"],
        "git.createDetachedWorktree" => &["cwd", "path", "copyChangesFrom"],
        "git.handoffThread" => &["cwd", "worktreePath", "associatedWorktreePath"],
        _ => &[],
    }
}

/// Checks that the folders a request names belong to the calling client.
/// `scope` is the ownership scope (see [`ownership_scope`]).
pub fn guard_client_paths(
    state: &AppState,
    scope: &str,
    method: &str,
    payload: &Value,
) -> Result<(), RpcError> {
    let fields = client_path_fields(method);
    if fields.is_empty() {
        return Ok(());
    }
    let model = ClientReadModel::load(state);
    let worktrees_dir = state.config.worktrees_dir.as_path();
    let home_dir = state.config.home_dir.as_path();

    // A preview grant names the file `projects.readFile` serves, whatever `cwd` says, so the
    // grant's file is what must be this client's to preview.
    if method == "projects.readFile" {
        if let Some(granted) = payload
            .get("previewGrant")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|grant| crate::http_native::lookup_local_file_preview_grant(state, grant))
        {
            let granted = granted.to_string_lossy().into_owned();
            return if client_may_create_preview_grant(
                &model,
                scope,
                worktrees_dir,
                home_dir,
                &granted,
            ) {
                Ok(())
            } else {
                Err(folder_denied())
            };
        }
    }

    for field in fields {
        let Some(value) = payload.get(*field).and_then(Value::as_str) else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        let allowed = if method == "projects.createLocalFilePreviewGrant" {
            client_may_create_preview_grant(&model, scope, worktrees_dir, home_dir, value)
        } else {
            client_may_use_path(&model, scope, worktrees_dir, value)
        };
        if !allowed {
            return Err(folder_denied());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Item ownership of non-orchestration RPCs (wsRpc.ts requireClient*)
// ---------------------------------------------------------------------------

/// A draft chat's terminal opens before its thread exists, so the opener stands in as its
/// owner until the thread is created. Entries live until restart, like the TS server.
static TERMINAL_OPENERS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn terminal_owner(model: &ClientReadModel, thread_id: &str) -> Option<Option<String>> {
    if let Some(owner) = model.thread_owner(thread_id) {
        return Some(owner.map(ToString::to_string));
    }
    TERMINAL_OPENERS
        .lock()
        .ok()?
        .get(thread_id)
        .map(|opener| Some(opener.clone()))
}

/// Whether a terminal event for `thread_id` may be shown to `scope`.
pub fn terminal_visible(model: &ClientReadModel, scope: &str, thread_id: &str) -> bool {
    terminal_owner(model, thread_id) == Some(Some(scope.to_string()))
}

/// After `terminal.open` / `terminal.restart`, remembers the opener of a draft thread.
pub fn remember_terminal_opener(state: &AppState, scope: &str, thread_id: &str) {
    let model = ClientReadModel::load(state);
    if model.thread_owner(thread_id).is_none() {
        if let Ok(mut openers) = TERMINAL_OPENERS.lock() {
            openers.insert(thread_id.to_string(), scope.to_string());
        }
    }
}

enum ItemCheck {
    Project(&'static str),
    Thread(&'static str),
    Terminal,
    Flow,
    Automation(&'static str),
    AutomationRun,
    /// A folder the request may name anywhere on the host, except another client's.
    OtherClientsPath(&'static str),
    OwnerOnly,
}

fn item_checks(method: &str) -> &'static [ItemCheck] {
    use ItemCheck::*;
    const PROJECT: &[ItemCheck] = &[Project("projectId")];
    const THREAD: &[ItemCheck] = &[Thread("threadId")];
    const HUB: &[ItemCheck] = &[
        Project("projectId"),
        Project("linkedProjectId"),
        Thread("threadId"),
    ];
    match method {
        "git.handoffThread"
        | "studio.listThreadOutputs"
        | "pullRequests.getAutoFix"
        | "pullRequests.setAutoFix"
        | "economy.agent"
        | "provider.compactThread"
        | "server.generatePromptSuggestion"
        | "provider.getContextUsage"
        | "provider.getMcpStatus"
        | "computer.getThreadState"
        | "computer.setControlEnabled" => THREAD,
        "githubInbox.issueDetail"
        | "githubInbox.issueComment"
        | "pullRequests.detail"
        | "pullRequests.diff"
        | "pullRequests.action"
        | "pullRequests.comment"
        | "pullRequests.setPinned"
        | "flow.start"
        | "flow.saveSpec"
        | "flow.specs"
        | "cyberSecurity.status"
        | "cyberSecurity.start"
        | "cyberSecurity.setFindingStatus"
        | "automation.create"
        | "todo.create" => PROJECT,
        "todo.update" => &[Project("projectId"), Thread("threadId")],
        "flow.get" | "flow.action" | "ledger.list" | "sap.list" => &[Flow],
        "flow.killAll" | "ledger.verify" | "ledger.export" | "learning.status"
        | "learning.prepare" | "library.list" => &[OwnerOnly],
        "automation.getMemory" | "automation.delete" => {
            &[Automation("id"), Automation("automationId")]
        }
        "automation.runNow" | "automation.resolveProposal" => &[Automation("automationId")],
        "automation.update" => &[Automation("id"), Project("projectId")],
        "automation.cancelRun" | "automation.markRunRead" | "automation.archiveRun" => {
            &[AutomationRun]
        }
        "terminal.open" | "terminal.write" | "terminal.ackOutput" | "terminal.resize"
        | "terminal.clear" | "terminal.restart" | "terminal.close" => &[Terminal],
        "projectAgent.configure" => &[Project("projectId"), OtherClientsPath("libraryPath")],
        "projectAgent.getOverview"
        | "projectAgent.linkProject"
        | "projectAgent.unlinkProject"
        | "projectAgent.pause"
        | "projectAgent.resume"
        | "projectAgent.archive"
        | "projectAgent.unarchive"
        | "projectAgent.restartCoordinator"
        | "projectAgent.delete"
        | "projectAgent.startGoal"
        | "projectAgent.updateGoal"
        | "projectAgent.pauseGoal"
        | "projectAgent.resumeGoal"
        | "projectAgent.stopGoal"
        | "projectAgent.listTasks"
        | "projectAgent.createTask"
        | "projectAgent.updateTask"
        | "projectAgent.listEvidence"
        | "projectAgent.listThreadIndex"
        | "projectAgent.excludeThread"
        | "projectAgent.backfillSummaries"
        | "projectAgent.listActivity"
        | "projectAgent.listDocuments"
        | "projectAgent.readDocument"
        | "projectAgent.writeDocument"
        | "projectAgent.exportDocuments"
        | "projectAgent.refreshDigest"
        | "projectAgent.resolveWorker"
        | "projectAgent.subscribe" => HUB,
        _ if method.starts_with("projectAgent.library.") => PROJECT,
        _ => &[],
    }
}

fn project_id_of_record(record: Option<Value>) -> Option<String> {
    let record = record?;
    record
        .get("projectId")
        .or_else(|| record.pointer("/run/projectId"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

/// Fails when a project, thread or other item the request names exists but belongs to another
/// client. Unknown ids pass (a draft chat's thread does not exist yet), like the TS server.
pub fn require_client_items(
    state: &AppState,
    scope: &str,
    method: &str,
    payload: &Value,
) -> Result<(), RpcError> {
    let checks = item_checks(method);
    if checks.is_empty() {
        return Ok(());
    }
    let model = ClientReadModel::load(state);
    let project_ok = |project_id: Option<&str>| match project_id {
        None => true,
        Some(id) => model.project_owner(id).is_none() || model.owns_project(scope, id),
    };
    let thread_ok = |thread_id: Option<&str>| match thread_id {
        None => true,
        Some(id) => model.thread_owner(id).is_none() || model.owns_thread(scope, id),
    };
    let lookup = |f: &dyn Fn(&saint_sqlite::SqliteStore) -> Option<Value>| {
        state
            .db
            .as_ref()
            .and_then(|db| db.lock().ok().and_then(|g| f(&g)))
    };
    for check in checks {
        let ok = match check {
            ItemCheck::Project(field) => project_ok(str_field(payload, field)),
            ItemCheck::Thread(field) => thread_ok(str_field(payload, field)),
            ItemCheck::Terminal => match str_field(payload, "threadId") {
                None => true,
                Some(id) => match terminal_owner(&model, id) {
                    None => true,
                    Some(owner) => owner.as_deref() == Some(scope),
                },
            },
            ItemCheck::Flow => {
                let project = str_field(payload, "flowId").and_then(|id| {
                    project_id_of_record(lookup(&|db| db.get_flow_run_view(id).ok().flatten()))
                });
                project_ok(project.as_deref())
            }
            ItemCheck::Automation(field) => {
                let project = str_field(payload, field).and_then(|id| {
                    project_id_of_record(lookup(&|db| db.get_automation_json(id).ok().flatten()))
                });
                project_ok(project.as_deref())
            }
            ItemCheck::AutomationRun => {
                let project = str_field(payload, "runId").and_then(|id| {
                    project_id_of_record(lookup(&|db| {
                        db.get_automation_run_json(id).ok().flatten()
                    }))
                });
                project_ok(project.as_deref())
            }
            ItemCheck::OtherClientsPath(field) => {
                match str_field(payload, field)
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                {
                    // A relative path is the handler's to refuse.
                    Some(path) if Path::new(path).is_absolute() => {
                        if !client_may_download_path(
                            &model,
                            scope,
                            &state.config.worktrees_dir,
                            path,
                        ) {
                            return Err(folder_denied());
                        }
                        true
                    }
                    _ => true,
                }
            }
            ItemCheck::OwnerOnly => {
                return Err(RpcError::new(OWNER_ONLY));
            }
        };
        if !ok {
            return Err(item_denied());
        }
    }
    Ok(())
}

/// `requireClientThread` for the orchestration RPCs: an existing thread must be this client's.
pub fn require_client_thread(
    model: &ClientReadModel,
    scope: &str,
    thread_id: Option<&str>,
) -> Result<(), RpcError> {
    let foreign = thread_id
        .filter(|id| !id.is_empty())
        .is_some_and(|id| model.thread_owner(id).is_some() && !model.owns_thread(scope, id));
    if foreign {
        return Err(item_denied());
    }
    Ok(())
}

/// `requireClientProject` for the orchestration RPCs: an existing project must be this client's.
pub fn require_client_project(
    model: &ClientReadModel,
    scope: &str,
    project_id: Option<&str>,
) -> Result<(), RpcError> {
    let foreign = project_id
        .filter(|id| !id.is_empty())
        .is_some_and(|id| model.project_owner(id).is_some() && !model.owns_project(scope, id));
    if foreign {
        return Err(item_denied());
    }
    Ok(())
}

/// Narrows a `projectAgent.listSummaries` reply to the client's own hubs.
pub fn scope_hub_summaries_to_client(state: &AppState, scope: &str, reply: &mut Value) {
    let Some(summaries) = reply.get_mut("summaries").and_then(Value::as_array_mut) else {
        return;
    };
    let model = ClientReadModel::load(state);
    summaries.retain(|summary| {
        str_field(summary, "projectId").is_some_and(|id| model.owns_project(scope, id))
    });
}

/// Whether [`require_client_items`] checks anything for `method`.
pub fn has_item_checks(method: &str) -> bool {
    !item_checks(method).is_empty()
}

// ---------------------------------------------------------------------------
// HTTP routes (http.ts clientAccessDenied)
// ---------------------------------------------------------------------------

/// What an HTTP access check sees: the read model, the caller and the server state.
pub struct HttpAccess<'a> {
    pub model: &'a ClientReadModel,
    pub scope: &'a str,
    pub state: &'a AppState,
}

impl HttpAccess<'_> {
    pub fn may_use_path(&self, path: &str) -> bool {
        client_may_use_path(
            self.model,
            self.scope,
            &self.state.config.worktrees_dir,
            path,
        )
    }

    pub fn may_use_thread(&self, thread_id: &str) -> bool {
        self.model.thread_owner(thread_id).is_none()
            || self.model.owns_thread(self.scope, thread_id)
    }

    pub fn may_use_project(&self, project_id: &str) -> bool {
        self.model.project_owner(project_id).is_none()
            || self.model.owns_project(self.scope, project_id)
    }

    pub fn may_download_path(&self, path: &str) -> bool {
        client_may_download_path(
            self.model,
            self.scope,
            &self.state.config.worktrees_dir,
            path,
        )
    }

    pub fn may_create_preview_grant(&self, path: &str) -> bool {
        client_may_create_preview_grant(
            self.model,
            self.scope,
            &self.state.config.worktrees_dir,
            &self.state.config.home_dir,
            path,
        )
    }

    pub fn owned_by_another_client(&self, path: &str) -> bool {
        is_owned_by_another_client(self.model, self.scope, path)
    }
}

/// On a client-scoped server, a 403 `{error: ITEM_DENIED}` unless the request's `client`
/// query parameter names a valid client that passes `check`. Always `None` (allowed) on an
/// unscoped server. The check touches the filesystem, so it runs off the async runtime.
pub async fn http_access_denied<F>(
    state: &std::sync::Arc<AppState>,
    params: &HashMap<String, String>,
    check: F,
) -> Option<axum::response::Response>
where
    F: FnOnce(&HttpAccess<'_>) -> bool + Send + 'static,
{
    if !state.config.client_scoped {
        return None;
    }
    let scope = params
        .get("client")
        .map(|s| s.trim().to_string())
        .filter(|s| crate::rpc_ws::is_valid_remote_client_id(s));
    let allowed = match scope {
        None => false,
        Some(scope) => {
            let state = state.clone();
            tokio::task::spawn_blocking(move || {
                let model = ClientReadModel::load(&state);
                check(&HttpAccess {
                    model: &model,
                    scope: &scope,
                    state: &state,
                })
            })
            .await
            .unwrap_or(false)
        }
    };
    if allowed {
        return None;
    }
    use axum::response::IntoResponse;
    Some(
        (
            axum::http::StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({ "error": ITEM_DENIED })),
        )
            .into_response(),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    use super::*;
    use crate::rpc::orchestration::{dispatch_command_scoped, handle_with_scope};
    use crate::rpc_ws::RpcOutcome;

    const CLIENT_A: &str = "desktop-a-1a2b3c4d";
    const CLIENT_B: &str = "desktop-b-5e6f7a8b";

    struct Fixture {
        state: Arc<AppState>,
        base: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn fixture(scoped: bool) -> Fixture {
        let base = std::env::temp_dir().join(format!("saint-client-access-{}", Uuid::new_v4()));
        std::fs::create_dir_all(base.join("worktrees")).unwrap();
        let mut state = AppState::with_db(None, None);
        let mut config = (*state.config).clone();
        config.client_scoped = scoped;
        config.worktrees_dir = base.join("worktrees");
        state.config = Arc::new(config);
        Fixture {
            state: Arc::new(state),
            base,
        }
    }

    fn dir(fx: &Fixture, name: &str) -> String {
        let path = fx.base.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path.to_string_lossy().into_owned()
    }

    async fn create_project(fx: &Fixture, scope: Option<&str>, id: &str, root: &str) {
        dispatch_command_scoped(
            fx.state.clone(),
            json!({
                "type": "project.create",
                "commandId": format!("cmd-{id}"),
                "projectId": id,
                "title": id,
                "workspaceRoot": root,
                "createdAt": "2026-01-01T00:00:00.000Z",
            }),
            scope,
        )
        .await
        .expect("project.create");
    }

    async fn create_thread(
        fx: &Fixture,
        scope: Option<&str>,
        id: &str,
        project: &str,
        worktree: Option<&str>,
    ) -> Result<Value, RpcError> {
        dispatch_command_scoped(
            fx.state.clone(),
            json!({
                "type": "thread.create",
                "commandId": format!("cmd-{id}"),
                "threadId": id,
                "projectId": project,
                "title": id,
                "modelSelection": { "provider": "codex", "model": "gpt-5.4" },
                "runtimeMode": "full-access",
                "interactionMode": "default",
                "branch": null,
                "worktreePath": worktree,
                "createdAt": "2026-01-01T00:00:00.000Z",
            }),
            scope,
        )
        .await
    }

    async fn unary(fx: &Fixture, scope: Option<&str>, method: &str, payload: Value) -> Value {
        let (tx, _rx) = mpsc::channel(8);
        match handle_with_scope(
            fx.state.clone(),
            method,
            payload,
            "req-1".to_string(),
            tx,
            scope.map(ToString::to_string),
        )
        .await
        {
            RpcOutcome::Unary(result) => result.expect("unary ok"),
            _ => panic!("expected a unary reply"),
        }
    }

    #[tokio::test]
    async fn project_create_persists_the_creating_client_as_owner() {
        let fx = fixture(true);
        let root = dir(&fx, "a-root");
        create_project(&fx, Some(CLIENT_A), "p-a", &root).await;
        let row = fx
            .state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .get_project_json("p-a")
            .unwrap()
            .unwrap();
        assert_eq!(row["ownerClientId"], CLIENT_A);
        // A forged owner in the command is overridden by the connection's client.
        let other = dir(&fx, "a-forged");
        dispatch_command_scoped(
            fx.state.clone(),
            json!({
                "type": "project.create",
                "commandId": "cmd-forged",
                "projectId": "p-forged",
                "title": "forged",
                "workspaceRoot": other,
                "ownerClientId": CLIENT_B,
                "createdAt": "2026-01-01T00:00:00.000Z",
            }),
            Some(CLIENT_A),
        )
        .await
        .unwrap();
        let model = ClientReadModel::load(&fx.state);
        assert_eq!(model.project_owner("p-forged"), Some(Some(CLIENT_A)));
    }

    #[tokio::test]
    async fn two_clients_may_add_the_same_folder() {
        let fx = fixture(true);
        let root = dir(&fx, "shared");
        create_project(&fx, Some(CLIENT_A), "p-a", &root).await;
        create_project(&fx, Some(CLIENT_B), "p-b", &root).await;
        let model = ClientReadModel::load(&fx.state);
        assert_eq!(model.project_owner("p-a"), Some(Some(CLIENT_A)));
        assert_eq!(model.project_owner("p-b"), Some(Some(CLIENT_B)));
    }

    #[tokio::test]
    async fn owned_path_is_allowed_and_another_clients_path_is_refused() {
        let fx = fixture(true);
        let a_root = dir(&fx, "a-root");
        let b_root = dir(&fx, "b-root");
        create_project(&fx, Some(CLIENT_A), "p-a", &a_root).await;
        create_project(&fx, Some(CLIENT_B), "p-b", &b_root).await;
        let model = ClientReadModel::load(&fx.state);
        let wt = &fx.state.config.worktrees_dir;
        let a_file = Path::new(&a_root).join("src").join("main.rs");
        assert!(client_may_use_path(&model, CLIENT_A, wt, &a_root));
        assert!(client_may_use_path(
            &model,
            CLIENT_A,
            wt,
            &a_file.to_string_lossy()
        ));
        assert!(!client_may_use_path(&model, CLIENT_A, wt, &b_root));
        // `..` cannot climb out of an owned root.
        let climb = Path::new(&a_root).join("..").join("b-root");
        assert!(!client_may_use_path(
            &model,
            CLIENT_A,
            wt,
            &climb.to_string_lossy()
        ));
        // A sibling whose name only starts with the root is not inside it.
        let sibling = format!("{a_root}-evil");
        assert!(!client_may_use_path(&model, CLIENT_A, wt, &sibling));
        assert!(!client_may_use_path(&model, CLIENT_A, wt, "relative/path"));

        let err = guard_client_paths(
            &fx.state,
            CLIENT_A,
            "projects.readFile",
            &json!({ "cwd": b_root, "relativePath": "x.txt" }),
        )
        .expect_err("another client's folder");
        assert_eq!(err.message, FOLDER_DENIED);
        guard_client_paths(&fx.state, CLIENT_A, "git.status", &json!({ "cwd": a_root }))
            .expect("own folder");
        // Rust-only alias fields are guarded too.
        assert!(guard_client_paths(
            &fx.state,
            CLIENT_A,
            "shell.openInEditor",
            &json!({ "cwd": b_root, "editor": "vscode" }),
        )
        .is_err());
        // Add-project methods are not held to roots.
        guard_client_paths(
            &fx.state,
            CLIENT_A,
            "projects.listDirectories",
            &json!({ "cwd": b_root }),
        )
        .expect("listDirectories is not path-guarded");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_path_checks_ignore_case() {
        let fx = fixture(true);
        let a_root = dir(&fx, "CaseRoot");
        create_project(&fx, Some(CLIENT_A), "p-a", &a_root).await;
        let model = ClientReadModel::load(&fx.state);
        let upper = a_root.to_uppercase();
        assert!(client_may_use_path(
            &model,
            CLIENT_A,
            &fx.state.config.worktrees_dir,
            &upper
        ));
    }

    fn try_symlink_dir(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            // Symlinks need Developer Mode or admin rights; a junction is the same escape
            // and needs neither.
            std::os::windows::fs::symlink_dir(target, link).is_ok()
                || std::process::Command::new("cmd")
                    .arg("/C")
                    .arg("mklink")
                    .arg("/J")
                    .arg(link)
                    .arg(target)
                    .output()
                    .is_ok_and(|out| out.status.success())
        }
    }

    #[tokio::test]
    async fn symlink_escape_out_of_an_owned_root_is_refused() {
        let fx = fixture(true);
        let a_root = dir(&fx, "a-root");
        let b_root = dir(&fx, "b-root");
        std::fs::write(Path::new(&b_root).join("secret.txt"), "b").unwrap();
        create_project(&fx, Some(CLIENT_A), "p-a", &a_root).await;
        create_project(&fx, Some(CLIENT_B), "p-b", &b_root).await;
        let link = Path::new(&a_root).join("escape");
        if !try_symlink_dir(Path::new(&b_root), &link) {
            eprintln!("skipping: this machine does not allow creating symlinks");
            return;
        }
        let model = ClientReadModel::load(&fx.state);
        let wt = &fx.state.config.worktrees_dir;
        let through_link = link.join("secret.txt");
        assert!(!client_may_use_path(
            &model,
            CLIENT_A,
            wt,
            &through_link.to_string_lossy()
        ));
        // A dangling symlink is followed as well.
        let dangling = Path::new(&a_root).join("dangling");
        if try_symlink_dir(&Path::new(&b_root).join("not-yet"), &dangling) {
            let path = dangling.join("file.txt");
            assert!(!client_may_use_path(
                &model,
                CLIENT_A,
                wt,
                &path.to_string_lossy()
            ));
        }
        // Downloads may not reach another client's folder through the link either.
        assert!(!client_may_download_path(
            &model,
            CLIENT_A,
            wt,
            &through_link.to_string_lossy()
        ));
    }

    #[tokio::test]
    async fn unclaimed_worktree_is_allowed_until_claimed_or_reserved_by_another_client() {
        let fx = fixture(true);
        let a_root = dir(&fx, "a-root");
        let b_root = dir(&fx, "b-root");
        create_project(&fx, Some(CLIENT_A), "p-a", &a_root).await;
        create_project(&fx, Some(CLIENT_B), "p-b", &b_root).await;
        let wt = fx.state.config.worktrees_dir.clone();
        let fresh = wt.join("repo").join("fresh-1");
        std::fs::create_dir_all(&fresh).unwrap();
        let fresh_s = fresh.to_string_lossy().into_owned();
        let model = ClientReadModel::load(&fx.state);
        assert!(client_may_use_path(&model, CLIENT_A, &wt, &fresh_s));
        // The shared worktrees folder itself is never a client's.
        assert!(!client_may_use_path(
            &model,
            CLIENT_A,
            &wt,
            &wt.to_string_lossy()
        ));

        // Reserved by B (B just created it): A may not use it, B may.
        let reserved = wt.join("repo").join(format!("reserved-{}", Uuid::new_v4()));
        let reserved_s = reserved.to_string_lossy().into_owned();
        reserve_created_worktree(&json!({ "worktree": { "path": reserved_s } }), CLIENT_B);
        assert!(!client_may_use_path(&model, CLIENT_A, &wt, &reserved_s));
        assert!(client_may_use_path(&model, CLIENT_B, &wt, &reserved_s));

        // Claimed by B's thread: A may no longer use it.
        create_thread(&fx, Some(CLIENT_B), "t-b", "p-b", Some(&fresh_s))
            .await
            .expect("B records the fresh worktree");
        let model = ClientReadModel::load(&fx.state);
        assert!(!client_may_use_path(&model, CLIENT_A, &wt, &fresh_s));
        assert!(client_may_use_path(&model, CLIENT_B, &wt, &fresh_s));
    }

    #[tokio::test]
    async fn commands_naming_another_clients_items_are_refused() {
        let fx = fixture(true);
        let a_root = dir(&fx, "a-root");
        let b_root = dir(&fx, "b-root");
        create_project(&fx, Some(CLIENT_A), "p-a", &a_root).await;
        create_project(&fx, Some(CLIENT_B), "p-b", &b_root).await;
        create_thread(&fx, Some(CLIENT_B), "t-b", "p-b", None)
            .await
            .unwrap();
        let err = create_thread(&fx, Some(CLIENT_A), "t-a", "p-b", None)
            .await
            .expect_err("A may not add a thread to B's project");
        assert_eq!(err.message, ITEM_DENIED);
        let err = dispatch_command_scoped(
            fx.state.clone(),
            json!({ "type": "thread.delete", "commandId": "cmd-del", "threadId": "t-b" }),
            Some(CLIENT_A),
        )
        .await
        .expect_err("A may not delete B's thread");
        assert_eq!(err.message, ITEM_DENIED);
        // Recording another client's folder as a worktree would make it A's root.
        let err = create_thread(&fx, Some(CLIENT_A), "t-a2", "p-a", Some(&b_root))
            .await
            .expect_err("A may not record B's folder");
        assert_eq!(err.message, FOLDER_DENIED);
        create_thread(&fx, Some(CLIENT_A), "t-a3", "p-a", None)
            .await
            .expect("own project");
    }

    #[tokio::test]
    async fn hubs_and_their_libraries_stay_with_the_client_that_made_them() {
        let fx = fixture(true);
        let a_root = dir(&fx, "a-hub");
        let b_root = dir(&fx, "b-hub");
        create_project(&fx, Some(CLIENT_A), "h-a", &a_root).await;
        create_project(&fx, Some(CLIENT_B), "h-b", &b_root).await;
        let payload = json!({ "projectId": "h-b", "relativePath": "x", "from": "x", "to": "y" });
        for method in [
            "projectAgent.library.list",
            "projectAgent.library.status",
            "projectAgent.library.history",
            "projectAgent.library.mkdir",
            "projectAgent.library.rename",
            "projectAgent.library.delete",
            "projectAgent.library.restore",
            "projectAgent.getOverview",
            "projectAgent.configure",
        ] {
            let refused = require_client_items(&fx.state, CLIENT_A, method, &payload)
                .expect_err("another client's hub");
            assert_eq!(refused.message, ITEM_DENIED, "{method}");
            require_client_items(&fx.state, CLIENT_B, method, &payload).expect("own hub");
        }

        // A library may live outside the project, but not in or above another client's folder.
        let configure = |path: &str| {
            let payload = json!({ "projectId": "h-a", "libraryPath": path });
            require_client_items(&fx.state, CLIENT_A, "projectAgent.configure", &payload)
        };
        configure(&dir(&fx, "elsewhere")).expect("an unclaimed folder");
        for path in [b_root.clone(), format!("{b_root}/library"), dir(&fx, "")] {
            let refused = configure(&path).expect_err("another client's folder");
            assert_eq!(refused.message, FOLDER_DENIED, "{path}");
        }

        let mut reply = json!({ "summaries": [{ "projectId": "h-a" }, { "projectId": "h-b" }] });
        scope_hub_summaries_to_client(&fx.state, CLIENT_A, &mut reply);
        assert_eq!(reply, json!({ "summaries": [{ "projectId": "h-a" }] }));
    }

    #[tokio::test]
    async fn snapshots_and_search_show_only_the_callers_items() {
        let fx = fixture(true);
        let a_root = dir(&fx, "a-root");
        let b_root = dir(&fx, "b-root");
        create_project(&fx, Some(CLIENT_A), "p-a", &a_root).await;
        create_project(&fx, Some(CLIENT_B), "p-b", &b_root).await;
        create_thread(&fx, Some(CLIENT_A), "t-a", "p-a", None)
            .await
            .unwrap();
        create_thread(&fx, Some(CLIENT_B), "t-b", "p-b", None)
            .await
            .unwrap();

        for method in [
            "orchestration.getSnapshot",
            "orchestration.getShellSnapshot",
        ] {
            let snap = unary(&fx, Some(CLIENT_A), method, json!({})).await;
            let ids = |key: &str| -> Vec<String> {
                snap[key]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v["id"].as_str().unwrap().to_string())
                    .collect()
            };
            assert_eq!(ids("projects"), vec!["p-a"], "{method}");
            assert_eq!(ids("threads"), vec!["t-a"], "{method}");
        }
        let detail = unary(
            &fx,
            Some(CLIENT_A),
            "orchestration.getThreadDetailSnapshot",
            json!({ "threadId": "t-b" }),
        )
        .await;
        assert!(detail.is_null());

        let (tx, _rx) = mpsc::channel(8);
        let RpcOutcome::Unary(Err(err)) = handle_with_scope(
            fx.state.clone(),
            "orchestration.subscribeThread",
            json!({ "threadId": "t-b" }),
            "req-2".to_string(),
            tx,
            Some(CLIENT_A.to_string()),
        )
        .await
        else {
            panic!("subscribing to another client's thread must fail");
        };
        assert_eq!(err.code.as_deref(), Some("THREAD_SNAPSHOT_NOT_FOUND"));
    }

    #[tokio::test]
    async fn event_filters_keep_only_the_callers_aggregates() {
        let fx = fixture(true);
        let a_root = dir(&fx, "a-root");
        let b_root = dir(&fx, "b-root");
        create_project(&fx, Some(CLIENT_A), "p-a", &a_root).await;
        create_project(&fx, Some(CLIENT_B), "p-b", &b_root).await;
        let model = ClientReadModel::load(&fx.state);
        let mut keep = ClientEventFilter::new(&model, CLIENT_A);
        let ev = |kind: &str, id: &str, payload: Value| json!({ "aggregateKind": kind, "aggregateId": id, "type": "x", "payload": payload });
        assert!(keep.keep(&ev("project", "p-a", json!({}))));
        assert!(!keep.keep(&ev("project", "p-b", json!({}))));
        // Learns new threads from their creation event.
        assert!(keep.keep(&ev("thread", "t-new-a", json!({ "projectId": "p-a" }))));
        assert!(keep.keep(&ev("thread", "t-new-a", json!({}))));
        assert!(!keep.keep(&ev("thread", "t-new-b", json!({ "projectId": "p-b" }))));
        assert!(keep.keep(&ev("space", "s-a", json!({ "ownerClientId": CLIENT_A }))));
        assert!(!keep.keep(&ev("space", "s-b", json!({ "ownerClientId": CLIENT_B }))));
        assert!(!keep.keep(&ev("thread", "t-unknown", json!({}))));

        let mut shell = ClientShellFilter::new(&model, CLIENT_A);
        assert!(shell
            .filter(json!({ "kind": "project-upserted", "project": { "id": "p-b", "ownerClientId": CLIENT_B } }))
            .is_none());
        assert!(shell
            .filter(
                json!({ "kind": "thread-upserted", "thread": { "id": "t1", "projectId": "p-a" } })
            )
            .is_some());
        assert!(shell
            .filter(
                json!({ "kind": "thread-upserted", "thread": { "id": "t2", "projectId": "p-b" } })
            )
            .is_none());
        assert!(shell
            .filter(json!({ "kind": "thread-removed", "threadId": "t2" }))
            .is_none());
        assert!(shell
            .filter(json!({ "kind": "thread-removed", "threadId": "t1" }))
            .is_some());
    }

    #[tokio::test]
    async fn unscoped_server_passes_everything_through() {
        let fx = fixture(false);
        let a_root = dir(&fx, "a-root");
        // Even with a client key on the connection, an unscoped server has no owner scope.
        assert_eq!(ownership_scope(&fx.state, Some(CLIENT_A)), None);
        create_project(&fx, None, "p-a", &a_root).await;
        // A sent owner is not stored on an unscoped server (unchanged behavior).
        let forged = dir(&fx, "forged");
        dispatch_command_scoped(
            fx.state.clone(),
            json!({
                "type": "project.create",
                "commandId": "cmd-forged",
                "projectId": "p-forged",
                "title": "forged",
                "workspaceRoot": forged,
                "ownerClientId": CLIENT_B,
                "createdAt": "2026-01-01T00:00:00.000Z",
            }),
            None,
        )
        .await
        .unwrap();
        let model = ClientReadModel::load(&fx.state);
        assert_eq!(model.project_owner("p-a"), Some(None));
        assert_eq!(model.project_owner("p-forged"), Some(None));
        create_thread(&fx, None, "t-a", "p-a", None).await.unwrap();
        // Unowned data stays visible through the full dispatcher.
        let (tx, _rx) = mpsc::channel(8);
        let RpcOutcome::Unary(Ok(snap)) = crate::rpc::dispatch_with_scope(
            fx.state.clone(),
            "orchestration.getSnapshot".to_string(),
            json!({}),
            "req-3".to_string(),
            tx,
            Some(CLIENT_A.to_string()),
        )
        .await
        else {
            panic!("snapshot");
        };
        assert_eq!(snap["projects"].as_array().unwrap().len(), 2);
        assert_eq!(snap["threads"].as_array().unwrap().len(), 1);
        // HTTP checks are off.
        let params: HashMap<String, String> = HashMap::new();
        assert!(http_access_denied(&fx.state, &params, |_| false)
            .await
            .is_none());
        // Any folder may be named.
        let (tx, _rx) = mpsc::channel(8);
        let outcome = crate::rpc::dispatch_with_scope(
            fx.state.clone(),
            "git.status".to_string(),
            json!({ "cwd": fx.base.join("elsewhere").to_string_lossy() }),
            "req-4".to_string(),
            tx,
            Some(CLIENT_A.to_string()),
        )
        .await;
        if let RpcOutcome::Unary(Err(err)) = outcome {
            assert_ne!(err.message, FOLDER_DENIED);
        }
    }

    #[tokio::test]
    async fn scoped_http_checks_require_a_valid_client_param() {
        let fx = fixture(true);
        let a_root = dir(&fx, "a-root");
        create_project(&fx, Some(CLIENT_A), "p-a", &a_root).await;
        let mut params = HashMap::new();
        let root = a_root.clone();
        assert!(
            http_access_denied(&fx.state, &params, move |a| a.may_use_path(&root))
                .await
                .is_some()
        );
        params.insert("client".to_string(), CLIENT_A.to_string());
        let root = a_root.clone();
        assert!(
            http_access_denied(&fx.state, &params, move |a| a.may_use_path(&root))
                .await
                .is_none()
        );
        params.insert("client".to_string(), CLIENT_B.to_string());
        let root = a_root.clone();
        let denied = http_access_denied(&fx.state, &params, move |a| a.may_use_path(&root))
            .await
            .expect("another client is refused");
        assert_eq!(denied.status(), axum::http::StatusCode::FORBIDDEN);
    }
}
