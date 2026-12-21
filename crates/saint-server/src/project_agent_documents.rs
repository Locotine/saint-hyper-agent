//! Hub documents and shared memory (TypeScript `ProjectAgentService` `readDocument`,
//! `writeDocument`, `upsertSystemDocument`, `updateMemoryIndex`, `remember` and `forget`, the
//! `materializer.ts` disk mirror and the `@saint/shared/projectAgent` path rules). The user and
//! a hub's agent threads go through the same checks; each caller passes who is acting.

use std::path::PathBuf;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::project_agent::require_group_coordinator_project;
use crate::rpc_ws::RpcError;
use crate::AppState;

pub(crate) const MEMORY_AUTO_DOCUMENT_PATH: &str = "memory/MEMORY.md";
const MEMORY_DOCUMENT_PREFIX: &str = "memory/";
const MEMORY_THREAD_DOCUMENT_PREFIX: &str = "memory/threads/";
const MEMORY_NOTES_DOCUMENT_PREFIX: &str = "memory/notes/";
/// `PROJECT_AGENT_WORKER_INBOX_PREFIX`.
const WORKER_INBOX_PREFIX: &str = "inbox/";
const MEMORY_INDEX_MAX_ENTRIES: usize = 256;

/// Who acts on a hub (TypeScript `ProjectAgentPrincipal`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActorKind {
    User,
    Coordinator,
    Worker,
    GroupMember,
    Unmanaged,
}

impl ActorKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Coordinator => "coordinator",
            Self::Worker => "worker",
            Self::GroupMember => "group-member",
            Self::Unmanaged => "unmanaged",
        }
    }
}

/// The acting principal: the user, or an agent thread acting in its project.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Actor<'a> {
    pub kind: ActorKind,
    pub thread_id: Option<&'a str>,
    pub project_id: Option<&'a str>,
}

impl Actor<'static> {
    pub(crate) const USER: Actor<'static> = Actor {
        kind: ActorKind::User,
        thread_id: None,
        project_id: None,
    };
}

impl Actor<'_> {
    /// The activity actor of an agent's memory write: the coordinator, or else a worker.
    fn agent_activity_kind(&self) -> &'static str {
        if self.kind == ActorKind::Coordinator {
            "coordinator"
        } else {
            "worker"
        }
    }
}

fn db<T>(
    state: &AppState,
    f: impl FnOnce(&saint_sqlite::SqliteStore) -> Result<T, saint_sqlite::SqliteStoreError>,
) -> Result<T, RpcError> {
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let guard = db
        .lock()
        .map_err(|_| RpcError::new("Database lock poisoned"))?;
    f(&guard).map_err(|e| RpcError::new(e.to_string()))
}

fn publish(state: &AppState, event: Value) {
    let _ = state.events.project_agent.send(event);
}

fn now_iso() -> String {
    crate::rpc::features::now_iso()
}

/// TypeScript `requireProjectAccess`: an agent stays in its own project, which must be a hub.
pub(crate) fn require_project_access(
    state: &AppState,
    actor: &Actor<'_>,
    project_id: &str,
) -> Result<(), RpcError> {
    if actor.kind != ActorKind::User && actor.project_id != Some(project_id) {
        return Err(RpcError::with_code(
            "This thread cannot access another project's coordinator.",
            "FORBIDDEN",
        ));
    }
    require_group_coordinator_project(state, project_id)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Paths (`@saint/shared/projectAgent`)
// ---------------------------------------------------------------------------------------------

fn is_windows_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// TypeScript `normalizeProjectDocumentPath`.
pub(crate) fn normalize_document_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return Err("Document path is empty.".into());
    }
    if trimmed.starts_with('/') || is_windows_drive(&trimmed) {
        return Err("Document path must be relative.".into());
    }
    let segments: Vec<&str> = trimmed
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    if segments.is_empty() {
        return Err("Document path is empty.".into());
    }
    if let Some(bad) = segments
        .iter()
        .find(|segment| **segment == ".." || segment.contains('\0'))
    {
        return Err(format!("Document path rejects segment \"{bad}\"."));
    }
    Ok(segments.join("/"))
}

fn is_inbox_path(path: &str) -> bool {
    path.starts_with(WORKER_INBOX_PREFIX)
}

fn is_user_owned_path(path: &str) -> bool {
    path == "instructions.md" || path == "notes.md"
}

fn is_coordinator_curated_path(path: &str) -> bool {
    path == "decisions.md" || path.starts_with("docs/")
}

fn is_generated_path(path: &str) -> bool {
    path == "overview.md" || path == "archived.md"
}

fn is_memory_path(path: &str) -> bool {
    path.starts_with(MEMORY_DOCUMENT_PREFIX)
}

/// The id inside `prefix<id>.md`, when `path` is a direct child file of `prefix`.
fn direct_markdown_child<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(prefix)?.strip_suffix(".md")?;
    (!rest.contains('/')).then_some(rest)
}

fn is_memory_note_path(path: &str) -> bool {
    direct_markdown_child(path, MEMORY_NOTES_DOCUMENT_PREFIX).is_some()
}

/// TypeScript `canWriteMemoryDocument`.
fn can_write_memory_document(path: &str, actor: &Actor<'_>) -> bool {
    if path == MEMORY_AUTO_DOCUMENT_PATH {
        return matches!(actor.kind, ActorKind::User | ActorKind::Coordinator);
    }
    if is_memory_note_path(path) {
        return actor.kind == ActorKind::User;
    }
    let Some(thread_id) = direct_markdown_child(path, MEMORY_THREAD_DOCUMENT_PREFIX) else {
        return false;
    };
    matches!(
        actor.kind,
        ActorKind::Worker | ActorKind::Coordinator | ActorKind::GroupMember
    ) && actor.thread_id == Some(thread_id)
}

/// TypeScript `GROUP_MEMORY_NOTE_PATTERN`: `memory/YYYY-MM-DD-<slug>.md`, the dated notes a hub
/// thread may forget.
fn is_group_memory_note(path: &str) -> bool {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| {
            regex::Regex::new(r"^memory/\d{4}-\d{2}-\d{2}-[a-z0-9][a-z0-9-]*\.md$").unwrap()
        })
        .is_match(path)
}

// ---------------------------------------------------------------------------------------------
// Disk mirror (`materializer.ts`)
// ---------------------------------------------------------------------------------------------

/// TypeScript `hashDocumentContent`.
pub(crate) fn hash_document_content(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn mirror_path(state: &AppState, project_id: &str, logical_path: &str) -> PathBuf {
    state
        .config
        .state_dir
        .join("project-context")
        .join(project_id)
        .join(logical_path)
}

/// TypeScript `readProjectDocumentMirror`, with its failures read as "no file" as every caller
/// does: only a regular file counts.
fn read_mirror(state: &AppState, project_id: &str, logical_path: &str) -> Option<String> {
    let path = mirror_path(state, project_id, logical_path);
    let metadata = std::fs::metadata(&path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    std::fs::read(&path)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// TypeScript `writeProjectDocumentMirror`.
fn write_mirror(
    state: &AppState,
    project_id: &str,
    logical_path: &str,
    content: &str,
) -> Result<(), RpcError> {
    crate::keybindings::write_file_atomically(
        &mirror_path(state, project_id, logical_path),
        content.as_bytes(),
    )
    .map_err(|_| RpcError::new("Failed to materialize project document."))
}

// ---------------------------------------------------------------------------------------------
// Read and write
// ---------------------------------------------------------------------------------------------

/// TypeScript `readDocument`: the head (with the disk state compared against the last sync),
/// the revision and the history.
pub(crate) fn read_document(
    state: &AppState,
    actor: &Actor<'_>,
    project_id: &str,
    raw_path: &str,
    revision: Option<i64>,
) -> Result<Value, RpcError> {
    require_project_access(state, actor, project_id)?;
    let logical_path =
        normalize_document_path(raw_path).map_err(|m| RpcError::with_code(m, "INVALID_INPUT"))?;
    let head = db(state, |s| {
        s.get_project_agent_document_head(project_id, &logical_path)
    })?
    .ok_or_else(|| RpcError::with_code("Document was not found.", "NOT_FOUND"))?;
    let read = db(state, |s| {
        s.read_project_agent_document(project_id, &logical_path, revision)
    })?
    .ok_or_else(|| RpcError::with_code("Document revision was not found.", "NOT_FOUND"))?;
    let disk_hash =
        read_mirror(state, project_id, &logical_path).map(|d| hash_document_content(&d));
    let content_hash = head["contentHash"].as_str().unwrap_or_default();
    let synced = head["diskHash"].as_str().unwrap_or(content_hash);
    let conflict_pending = disk_hash
        .as_deref()
        .is_some_and(|hash| hash != synced && hash != content_hash);
    let mut head = head;
    head["diskHash"] = json!(disk_hash);
    head["conflictPending"] = json!(conflict_pending);
    Ok(json!({
        "head": head,
        "document": read["document"],
        "history": read["history"],
    }))
}

/// `ProjectAgentWriteDocumentInput`, decoded.
pub(crate) struct WriteDocument<'a> {
    pub request_id: &'a str,
    pub project_id: &'a str,
    pub logical_path: &'a str,
    pub expected_revision: Option<i64>,
    pub content: &'a str,
    pub sources: &'a Value,
    pub import_external: bool,
}

fn forbidden(message: &str) -> RpcError {
    RpcError::with_code(message, "FORBIDDEN")
}

fn conflict(message: &str) -> RpcError {
    RpcError::with_code(message, "CONFLICT")
}

/// TypeScript `writeDocument`: who may write where, the expected revision, and a Markdown file
/// changed outside Saint is never overwritten unless imported explicitly.
pub(crate) fn write_document(
    state: &AppState,
    actor: &Actor<'_>,
    input: &WriteDocument<'_>,
) -> Result<Value, RpcError> {
    let project_id = input.project_id;
    require_project_access(state, actor, project_id)?;
    if let Some(previous) = replay_receipt(state, input.request_id)? {
        return Ok(previous);
    }
    let logical_path = normalize_document_path(input.logical_path)
        .map_err(|m| RpcError::with_code(m, "INVALID_INPUT"))?;
    let path = logical_path.as_str();
    let is_user = actor.kind == ActorKind::User;
    if is_memory_path(path) {
        if !can_write_memory_document(path, actor) {
            return Err(forbidden(
                "This principal cannot write that memory document.",
            ));
        }
        if path == MEMORY_AUTO_DOCUMENT_PATH && !is_user && input.expected_revision.is_none() {
            return Err(conflict(
                "Coordinator memory writes require the latest revision.",
            ));
        }
    } else if is_generated_path(path) && !is_user {
        return Err(forbidden("Generated views cannot be overwritten directly."));
    }
    if is_user_owned_path(path) && !is_user {
        return Err(forbidden(
            "Only the user can edit project instructions and notes.",
        ));
    }
    if is_inbox_path(path) {
        let allowed = match actor.kind {
            ActorKind::User | ActorKind::Coordinator => true,
            ActorKind::Worker => actor
                .thread_id
                .is_some_and(|thread| path.starts_with(&format!("inbox/{thread}/"))),
            ActorKind::GroupMember | ActorKind::Unmanaged => false,
        };
        if !allowed {
            return Err(forbidden("Workers can only write their own inbox entries."));
        }
    }
    // Curated docs are written by the user and the coordinator only.
    if is_coordinator_curated_path(path)
        && !matches!(actor.kind, ActorKind::User | ActorKind::Coordinator)
    {
        return Err(forbidden(
            "Only the user or the coordinator can rewrite curated project knowledge.",
        ));
    }
    // Unmanaged threads and plain group members only write their own memory file.
    if matches!(actor.kind, ActorKind::GroupMember | ActorKind::Unmanaged) && !is_memory_path(path)
    {
        return Err(forbidden(
            "This thread has no write access to project documents.",
        ));
    }
    let head = db(state, |s| {
        s.get_project_agent_document_head(project_id, path)
    })?;
    let current_revision = head
        .as_ref()
        .and_then(|h| h["revision"].as_i64())
        .unwrap_or(0);
    if input
        .expected_revision
        .is_some_and(|expected| expected != current_revision)
    {
        return Err(conflict(
            "Document changed. Reload and retry with the latest revision.",
        ));
    }
    let disk = read_mirror(state, project_id, path);
    if let (Some(head), false, Some(disk)) = (&head, input.import_external, &disk) {
        let disk_hash = hash_document_content(disk);
        let content_hash = head["contentHash"].as_str().unwrap_or_default();
        let synced = head["diskHash"].as_str().unwrap_or(content_hash);
        if disk_hash != synced && disk_hash != content_hash {
            return Err(conflict(
                "The Markdown file changed outside Saint. Import the external copy explicitly instead of overwriting it.",
            ));
        }
    }
    let content = match (&disk, input.import_external) {
        (Some(disk), true) => disk.as_str(),
        _ => input.content,
    };
    let author_kind = match actor.kind {
        ActorKind::User => "user",
        ActorKind::Coordinator => "coordinator",
        _ => "worker",
    };
    let content_hash = hash_document_content(content);
    // Keep the previous disk marker until the mirror write confirms, so a failed materialize
    // leaves the head's disk hash equal to the real file.
    let previous_disk_hash = match &head {
        Some(head) => head["diskHash"].as_str().map(ToString::to_string),
        None => Some(content_hash.clone()),
    };
    let (saved, _) = db(state, |s| {
        s.write_project_agent_document(
            project_id,
            path,
            (current_revision != 0).then_some(current_revision),
            content,
            author_kind,
            actor.thread_id,
            input.sources,
            previous_disk_hash.as_deref(),
        )
    })?
    .map_err(|_| {
        conflict("This project record changed. Reload and retry with the latest revision.")
    })?;
    write_mirror(state, project_id, path, content)?;
    db(state, |s| {
        s.mark_project_agent_document_disk_synced(project_id, path, &content_hash)
    })?;
    let now = saved["createdAt"].clone();
    publish(
        state,
        json!({
            "type": "document-head-updated",
            "head": {
                "projectId": project_id,
                "logicalPath": path,
                "revision": saved["revision"],
                "contentHash": saved["contentHash"],
                "diskHash": saved["contentHash"],
                "conflictPending": false,
                "updatedAt": now,
            },
        }),
    );
    append_activity(
        state,
        project_id,
        "document-written",
        author_kind,
        actor.thread_id,
        None,
        Some(&json!({ "path": path })),
        &format!("Wrote {path}"),
    )?;
    // User notes under memory/notes/ are indexed like remembered notes so every hub thread,
    // which only reads MEMORY.md, can reach them.
    if is_memory_note_path(path) {
        let first_line = content
            .split('\n')
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default();
        let heading = first_line.trim_start_matches('#').trim_start();
        let title = js_slice(&sanitize_memory_title(heading), 60);
        let title = if title.is_empty() {
            "Note".to_string()
        } else {
            title
        };
        let body = strip_heading_line(content);
        update_memory_index(
            state,
            project_id,
            path,
            &title,
            Some(&memory_note_summary(body)),
        )?;
    }
    save_receipt(state, input.request_id, project_id, "writeDocument", &saved);
    Ok(saved)
}

#[allow(clippy::too_many_arguments)]
fn append_activity(
    state: &AppState,
    project_id: &str,
    kind: &str,
    actor_kind: &str,
    actor_thread_id: Option<&str>,
    task_id: Option<&str>,
    source: Option<&Value>,
    summary: &str,
) -> Result<(), RpcError> {
    append_activity_for_goal(
        state,
        project_id,
        kind,
        actor_kind,
        actor_thread_id,
        None,
        task_id,
        source,
        summary,
    )
}

/// [`append_activity`] tied to a goal.
#[allow(clippy::too_many_arguments)]
pub(crate) fn append_activity_for_goal(
    state: &AppState,
    project_id: &str,
    kind: &str,
    actor_kind: &str,
    actor_thread_id: Option<&str>,
    goal_id: Option<&str>,
    task_id: Option<&str>,
    source: Option<&Value>,
    summary: &str,
) -> Result<(), RpcError> {
    let activity = db(state, |s| {
        s.append_project_agent_activity(
            project_id,
            kind,
            actor_kind,
            actor_thread_id,
            goal_id,
            task_id,
            source,
            summary,
        )
    })?;
    publish(
        state,
        json!({ "type": "activity-appended", "activity": activity }),
    );
    Ok(())
}

fn replay_receipt(state: &AppState, request_id: &str) -> Result<Option<Value>, RpcError> {
    Ok(db(state, |s| s.get_project_agent_receipt(request_id))?.map(|(_, value)| value))
}

fn save_receipt(
    state: &AppState,
    request_id: &str,
    project_id: &str,
    operation: &str,
    result: &Value,
) {
    if let Some(db) = state.db.as_ref() {
        if let Ok(guard) = db.lock() {
            let _ = guard.put_project_agent_receipt(request_id, project_id, operation, result);
        }
    }
}

/// TypeScript `upsertSystemDocument`: a system-authored revision, skipped when the content is
/// unchanged.
fn upsert_system_document(
    state: &AppState,
    project_id: &str,
    logical_path: &str,
    content: &str,
    author_thread_id: Option<&str>,
) -> Result<(), RpcError> {
    upsert_system_document_from(
        state,
        project_id,
        logical_path,
        content,
        author_thread_id,
        &json!([]),
    )
    .map(|_| ())
}

/// [`upsert_system_document`] with revision sources; `true` when a new revision was written.
pub(crate) fn upsert_system_document_from(
    state: &AppState,
    project_id: &str,
    logical_path: &str,
    content: &str,
    author_thread_id: Option<&str>,
    sources: &Value,
) -> Result<bool, RpcError> {
    let head = db(state, |s| {
        s.get_project_agent_document_head(project_id, logical_path)
    })?;
    let content_hash = hash_document_content(content);
    if head
        .as_ref()
        .is_some_and(|h| h["contentHash"].as_str() == Some(content_hash.as_str()))
    {
        return Ok(false);
    }
    let current_revision = head
        .as_ref()
        .and_then(|h| h["revision"].as_i64())
        .unwrap_or(0);
    let (saved, _) = db(state, |s| {
        s.write_project_agent_document(
            project_id,
            logical_path,
            (current_revision != 0).then_some(current_revision),
            content,
            "system",
            author_thread_id,
            sources,
            Some(&content_hash),
        )
    })?
    .map_err(|_| {
        conflict("This project record changed. Reload and retry with the latest revision.")
    })?;
    write_mirror(state, project_id, logical_path, content)?;
    publish(
        state,
        json!({
            "type": "document-head-updated",
            "head": {
                "projectId": project_id,
                "logicalPath": logical_path,
                "revision": saved["revision"],
                "contentHash": saved["contentHash"],
                "diskHash": saved["contentHash"],
                "conflictPending": false,
                "updatedAt": saved["createdAt"],
            },
        }),
    );
    Ok(true)
}

// ---------------------------------------------------------------------------------------------
// Shared memory
// ---------------------------------------------------------------------------------------------

/// JavaScript `String.prototype.slice(0, n)` in UTF-16 units, kept on a character boundary.
pub(crate) fn js_slice(text: &str, max_units: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for c in text.chars() {
        units += c.len_utf16();
        if units > max_units {
            break;
        }
        out.push(c);
    }
    out
}

/// `content.replace(/^#[^\n]*\n/, "")`.
fn strip_heading_line(content: &str) -> &str {
    if content.starts_with('#') {
        if let Some(end) = content.find('\n') {
            return &content[end + 1..];
        }
    }
    content
}

/// TypeScript `normalizeMemoryNote`.
fn normalize_memory_note(value: &str) -> String {
    let lower = value.to_lowercase();
    let mut out = String::new();
    let mut gap = false;
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
        } else {
            gap = true;
        }
    }
    out
}

/// TypeScript `memoryNoteBody`.
fn memory_note_body(content: &str) -> String {
    normalize_memory_note(strip_heading_line(content))
}

/// TypeScript `slugifyMemoryTitle`.
fn slugify_memory_title(value: &str) -> String {
    let normalized = normalize_memory_note(value).replace(' ', "-");
    let slug: String = normalized.chars().take(48).collect();
    let slug = slug.trim_end_matches('-').to_string();
    if slug.is_empty() {
        "note".into()
    } else {
        slug
    }
}

/// TypeScript `memoryNoteSummary`.
fn memory_note_summary(note: &str) -> String {
    match note.split('\n').find(|line| !line.trim().is_empty()) {
        Some(line) => js_slice(line.trim(), 140),
        None => js_slice(note, 140),
    }
}

/// TypeScript `sanitizeMemoryTitle`: control characters become spaces so a title cannot add
/// lines to MEMORY.md.
fn sanitize_memory_title(value: &str) -> String {
    let spaced: String = value
        .chars()
        .map(|c| {
            if (c as u32) <= 0x1f || (0x7f..=0x9f).contains(&(c as u32)) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let mut out = String::new();
    let mut run = String::new();
    for c in spaced.chars() {
        if c.is_whitespace() {
            run.push(c);
            continue;
        }
        if !run.is_empty() {
            if run.chars().count() >= 2 {
                out.push(' ');
            } else {
                out.push_str(&run);
            }
            run.clear();
        }
        out.push(c);
    }
    out.trim().to_string()
}

/// TypeScript `updateMemoryIndex`: one `- [title](path) — summary` line per note in MEMORY.md;
/// `summary: None` removes the note's line.
fn update_memory_index(
    state: &AppState,
    project_id: &str,
    logical_path: &str,
    title: &str,
    summary: Option<&str>,
) -> Result<(), RpcError> {
    let current = db(state, |s| {
        s.read_project_agent_document(project_id, MEMORY_AUTO_DOCUMENT_PATH, None)
    })?;
    let content = current
        .as_ref()
        .and_then(|read| read["document"]["content"].as_str())
        .unwrap_or("# Memory\n")
        .to_string();
    let mut lines: Vec<String> = content.split('\n').map(ToString::to_string).collect();
    // Match index lines by their exact link target, which closes the link before the summary.
    let target = format!("]({logical_path})");
    let targets_path = |line: &str| {
        line.starts_with("- [") && line.split(" — ").next().unwrap_or(line).ends_with(&target)
    };
    let index = lines.iter().position(|line| targets_path(line));
    match summary {
        None => match index {
            Some(index) => {
                lines.remove(index);
            }
            None => return Ok(()),
        },
        Some(summary) => {
            let entry = format!("- [{title}]({logical_path}) — {summary}");
            match index {
                Some(index) => lines[index] = entry,
                None => lines.push(entry),
            }
            // Drop the oldest entries first, never the one just written.
            while lines.iter().filter(|line| line.starts_with("- [")).count()
                > MEMORY_INDEX_MAX_ENTRIES
            {
                let Some(oldest) = lines
                    .iter()
                    .position(|line| line.starts_with("- [") && !targets_path(line))
                else {
                    break;
                };
                lines.remove(oldest);
            }
        }
    }
    let mut next = lines.join("\n");
    while next.contains("\n\n\n") {
        next = collapse_blank_runs(&next);
    }
    if !next.ends_with('\n') {
        next.push('\n');
    }
    upsert_system_document(state, project_id, MEMORY_AUTO_DOCUMENT_PATH, &next, None)
}

/// `text.replace(/\n{3,}/g, "\n\n")`.
fn collapse_blank_runs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut newlines = 0;
    for c in text.chars() {
        if c == '\n' {
            newlines += 1;
            continue;
        }
        out.push_str(if newlines >= 3 {
            "\n\n"
        } else {
            &"\n\n"[..newlines]
        });
        newlines = 0;
        out.push(c);
    }
    out.push_str(if newlines >= 3 {
        "\n\n"
    } else {
        &"\n\n"[..newlines]
    });
    out
}

/// The task a worker acts for (TypeScript `principal.taskId`): its managed worker's task when
/// that is in the same hub, or the task assigned to the thread.
pub(crate) fn worker_task_id(
    state: &AppState,
    actor: &Actor<'_>,
) -> Result<Option<String>, RpcError> {
    if actor.kind != ActorKind::Worker {
        return Ok(None);
    }
    let Some(thread_id) = actor.thread_id else {
        return Ok(None);
    };
    let task = db(state, |s| s.project_agent_task_for_thread(thread_id))?;
    Ok(task
        .filter(|(_, project)| Some(project.as_str()) == actor.project_id)
        .map(|(task_id, _)| task_id))
}

/// `ProjectAgentRememberInput`, decoded.
pub(crate) struct Remember<'a> {
    pub request_id: &'a str,
    pub project_id: &'a str,
    pub note: &'a str,
    pub title: Option<&'a str>,
}

/// TypeScript `remember`: saves a dated memory note and its MEMORY.md line; a near-identical
/// note lands on the existing file.
pub(crate) fn remember(
    state: &AppState,
    actor: &Actor<'_>,
    input: &Remember<'_>,
) -> Result<Value, RpcError> {
    let project_id = input.project_id;
    require_project_access(state, actor, project_id)?;
    if matches!(actor.kind, ActorKind::User | ActorKind::Unmanaged) {
        return Err(forbidden(
            "Only hub threads and the coordinator can save hub memory.",
        ));
    }
    if let Some(previous) = replay_receipt(state, input.request_id)? {
        return Ok(previous);
    }
    let note = input.note.trim();
    let title = {
        let sanitized = sanitize_memory_title(input.title.unwrap_or_default());
        if !sanitized.is_empty() {
            sanitized
        } else {
            let fallback = js_slice(&memory_note_summary(note), 60);
            if fallback.is_empty() {
                "Note".to_string()
            } else {
                fallback
            }
        }
    };
    let existing = read_group_memory_notes(state, project_id)?;
    let wanted = normalize_memory_note(note);
    let duplicate = existing.iter().find(|revision| {
        let have = memory_note_body(revision["content"].as_str().unwrap_or_default());
        have == wanted
            || (have.len() >= 40
                && wanted.len() >= 40
                && (have.contains(&wanted) || wanted.contains(&have)))
    });
    let thread_id = actor.thread_id;
    if let Some(duplicate) = duplicate {
        let path = duplicate["logicalPath"].as_str().unwrap_or_default();
        let have = memory_note_body(duplicate["content"].as_str().unwrap_or_default());
        // A new note containing the old one revises the same memory.
        let extends_existing = wanted != have && wanted.contains(&have);
        if extends_existing {
            upsert_system_document(
                state,
                project_id,
                path,
                &format!("# {title}\n\n{note}\n"),
                thread_id,
            )?;
        }
        update_memory_index(
            state,
            project_id,
            path,
            &title,
            Some(&memory_note_summary(note)),
        )?;
        let result = json!({ "path": path, "updated": extends_existing, "deduplicated": true });
        save_receipt(state, input.request_id, project_id, "remember", &result);
        return Ok(result);
    }
    let taken: std::collections::HashSet<&str> = existing
        .iter()
        .filter_map(|revision| revision["logicalPath"].as_str())
        .collect();
    let today: String = now_iso().chars().take(10).collect();
    let slug = slugify_memory_title(&title);
    let mut logical_path = format!("memory/{today}-{slug}.md");
    // Distinct notes with the same dated path fork into `-2`, `-3`… siblings.
    let mut counter = 2;
    while taken.contains(logical_path.as_str()) {
        logical_path = format!("memory/{today}-{slug}-{counter}.md");
        counter += 1;
    }
    upsert_system_document(
        state,
        project_id,
        &logical_path,
        &format!("# {title}\n\n{note}\n"),
        thread_id,
    )?;
    update_memory_index(
        state,
        project_id,
        &logical_path,
        &title,
        Some(&memory_note_summary(note)),
    )?;
    append_activity(
        state,
        project_id,
        "document-written",
        actor.agent_activity_kind(),
        thread_id,
        worker_task_id(state, actor)?.as_deref(),
        None,
        &format!("Remembered: {title}"),
    )?;
    let result = json!({ "path": logical_path, "updated": true, "deduplicated": false });
    save_receipt(state, input.request_id, project_id, "remember", &result);
    Ok(result)
}

/// TypeScript `readGroupMemoryNoteRevisions`: the latest revision of every dated memory note.
fn read_group_memory_notes(state: &AppState, project_id: &str) -> Result<Vec<Value>, RpcError> {
    let heads = db(state, |s| s.list_project_agent_documents(project_id, None))?;
    let paths: Vec<String> = heads
        .iter()
        .filter_map(|head| head["logicalPath"].as_str())
        .filter(|path| is_group_memory_note(path))
        .map(ToString::to_string)
        .collect();
    db(state, |s| {
        s.read_project_agent_latest_documents(project_id, &paths)
    })
}

/// TypeScript `forget`: removes a dated memory note, its disk mirror and its MEMORY.md line.
pub(crate) fn forget(
    state: &AppState,
    actor: &Actor<'_>,
    request_id: &str,
    project_id: &str,
    raw_path: &str,
) -> Result<Value, RpcError> {
    require_project_access(state, actor, project_id)?;
    if matches!(actor.kind, ActorKind::User | ActorKind::Unmanaged) {
        return Err(forbidden(
            "Only hub threads and the coordinator can remove hub memory.",
        ));
    }
    if let Some(previous) = replay_receipt(state, request_id)? {
        return Ok(previous);
    }
    let logical_path = normalize_document_path(raw_path).map_err(|_| {
        RpcError::with_code(
            format!("Memory path \"{raw_path}\" is not a valid document path."),
            "INVALID_INPUT",
        )
    })?;
    if !is_group_memory_note(&logical_path) {
        return Err(forbidden(
            "Only hub memory notes (memory/<date>-<slug>.md) can be forgotten.",
        ));
    }
    let head = db(state, |s| {
        s.get_project_agent_document_head(project_id, &logical_path)
    })?;
    if head.is_none() {
        let result = json!({ "deleted": false });
        save_receipt(state, request_id, project_id, "forget", &result);
        return Ok(result);
    }
    db(state, |s| {
        s.delete_project_agent_document(project_id, &logical_path)
    })?;
    match std::fs::remove_file(mirror_path(state, project_id, &logical_path)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(RpcError::new("Failed to remove the memory mirror file.")),
    }
    update_memory_index(state, project_id, &logical_path, "", None)?;
    append_activity(
        state,
        project_id,
        "document-written",
        actor.agent_activity_kind(),
        actor.thread_id,
        worker_task_id(state, actor)?.as_deref(),
        None,
        &format!("Forgot memory {logical_path}"),
    )?;
    let result = json!({ "deleted": true });
    save_receipt(state, request_id, project_id, "forget", &result);
    Ok(result)
}

// ---------------------------------------------------------------------------------------------
// Worker reports
// ---------------------------------------------------------------------------------------------

/// `ProjectAgentReportResultInput`, decoded.
pub(crate) struct ReportResult<'a> {
    pub project_id: &'a str,
    pub task_id: &'a str,
    pub attempt_id: Option<&'a str>,
    pub summary: &'a str,
    pub evidence_kind: &'a str,
}

/// TypeScript `reportResult`: records the reported evidence, quotes it on the worker's row and
/// moves a running task to review; returns the activity it appends.
pub(crate) fn report_result(
    state: &AppState,
    actor: &Actor<'_>,
    input: &ReportResult<'_>,
) -> Result<Value, RpcError> {
    if !matches!(
        actor.kind,
        ActorKind::Worker | ActorKind::Coordinator | ActorKind::User
    ) {
        return Err(forbidden("Unknown principal."));
    }
    let project_id = input.project_id;
    require_project_access(state, actor, project_id)?;
    let task_project = db(state, |s| s.project_agent_task_project(input.task_id))?
        .ok_or_else(|| RpcError::with_code("Task was not found.", "NOT_FOUND"))?;
    if task_project != project_id {
        return Err(forbidden("Task does not belong to this project."));
    }
    let task = db(state, |s| {
        s.get_project_agent_task(project_id, input.task_id)
    })?
    .ok_or_else(|| RpcError::with_code("Task was not found.", "NOT_FOUND"))?;
    if actor.kind == ActorKind::Worker
        && worker_task_id(state, actor)?.as_deref() != Some(input.task_id)
    {
        return Err(forbidden("Workers can only report their own task."));
    }
    let author_kind = actor.kind.as_str();
    let now = now_iso();
    db(state, |s| {
        s.insert_project_agent_evidence_from(
            project_id,
            Some(input.task_id),
            input.attempt_id,
            input.evidence_kind,
            "reported",
            author_kind,
            actor.thread_id,
            actor.thread_id,
            None,
            input.summary,
        )
    })?;
    if let Some(thread_id) = actor.thread_id {
        // Best effort, as in TypeScript: a missed summary only loses the quote.
        let _ = db(state, |s| {
            s.record_project_agent_worker_result(thread_id, input.summary, &now)
        });
    }
    if task["status"] == "running" {
        let revision = task["revision"].as_i64().unwrap_or(0);
        let saved = db(state, |s| {
            s.update_project_agent_task(
                project_id,
                input.task_id,
                revision,
                None,
                None,
                None,
                Some("review"),
                None,
                None,
                None,
            )
        })?
        .map_err(|_| RpcError::new("Failed to move task to review."))?;
        publish(state, json!({ "type": "task-upserted", "task": saved }));
    }
    let activity = db(state, |s| {
        s.append_project_agent_activity(
            project_id,
            "attempt-recorded",
            author_kind,
            actor.thread_id,
            task["goalId"].as_str(),
            Some(input.task_id),
            None,
            &format!(
                "Worker outcome recorded; task remains under review until accepted. {}",
                input.summary
            ),
        )
    })?;
    publish(
        state,
        json!({ "type": "activity-appended", "activity": activity }),
    );
    Ok(activity)
}

// ---------------------------------------------------------------------------------------------
// Context packet
// ---------------------------------------------------------------------------------------------

/// `PROJECT_AGENT_CONTEXT_BUDGET_CHARS`.
const CONTEXT_BUDGET_CHARS: usize = 32_000;

/// TypeScript `truncateToContextBudget`'s character count: the joined sections, capped at the
/// budget, in UTF-16 units.
fn context_character_count(sections: &[(&str, &str)]) -> usize {
    let full = sections
        .iter()
        .map(|(label, text)| format!("## {label}\n{text}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    full.encode_utf16().count().min(CONTEXT_BUDGET_CHARS)
}

/// TypeScript `buildContextPacket`: the bounded goal, instructions, decisions and tasks packet.
pub(crate) fn build_context_packet(
    state: &AppState,
    actor: &Actor<'_>,
    project_id: &str,
) -> Result<Value, RpcError> {
    require_project_access(state, actor, project_id)?;
    if db(state, |s| s.get_project_agent_config_row(project_id))?.is_none() {
        return Err(RpcError::with_code(
            "Project Coordinator is not configured.",
            "UNCONFIGURED",
        ));
    }
    let goal = db(state, |s| s.get_active_project_agent_goal(project_id))?;
    let content = |path: &str| -> Result<Option<String>, RpcError> {
        Ok(db(state, |s| {
            s.read_project_agent_document(project_id, path, None)
        })?
        .and_then(|read| {
            read["document"]["content"]
                .as_str()
                .map(ToString::to_string)
        }))
    };
    let instructions = content("instructions.md")?.unwrap_or_default();
    let decisions = content("decisions.md")?.unwrap_or_default();
    let playbook = content(crate::project_agent::playbook::PROJECT_BOT_PLAYBOOK_PATH)?
        .unwrap_or_else(|| crate::project_agent::playbook::PROJECT_BOT_PLAYBOOK.to_string());
    let (tasks, _) = db(state, |s| {
        s.list_project_agent_tasks(project_id, None, None, 40, false)
    })?;
    let digest = db(state, |s| s.get_project_agent_digest(project_id))?;
    let goal_text = goal
        .as_ref()
        .and_then(|g| g["objective"].as_str())
        .unwrap_or("None. Only create a goal if the user asked for one.")
        .to_string();
    let task_lines = tasks
        .iter()
        .map(|task| {
            format!(
                "- {} {}",
                task["status"].as_str().unwrap_or_default(),
                task["title"].as_str().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let character_count = context_character_count(&[
        (
            "Watch",
            crate::project_agent::playbook::PROJECT_BOT_WATCH_RULES,
        ),
        ("Goal", &goal_text),
        ("Instructions", &instructions),
        ("Decisions", &decisions),
        ("Playbook", &playbook),
        ("Tasks", &task_lines),
    ]);
    Ok(json!({
        "projectId": project_id,
        "goal": goal,
        "instructions": instructions,
        "relevantDecisions": decisions,
        "tasks": tasks,
        "documentReferences": [
            "instructions.md",
            "decisions.md",
            "overview.md",
            crate::project_agent::playbook::PROJECT_BOT_PLAYBOOK_PATH,
        ],
        "historicalCoverage": digest
            .as_ref()
            .map_or(json!("none"), |d| d["historicalCoverage"].clone()),
        "characterCount": character_count,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_follow_the_shared_rules() {
        assert_eq!(
            normalize_document_path(" ./docs//a.md ").unwrap(),
            "docs/a.md"
        );
        assert_eq!(normalize_document_path("a\\b").unwrap(), "a/b");
        assert_eq!(
            normalize_document_path("../x").unwrap_err(),
            "Document path rejects segment \"..\"."
        );
        assert_eq!(
            normalize_document_path("/abs").unwrap_err(),
            "Document path must be relative."
        );
        assert_eq!(
            normalize_document_path("C:x").unwrap_err(),
            "Document path must be relative."
        );
        assert_eq!(
            normalize_document_path("./.").unwrap_err(),
            "Document path is empty."
        );
        assert!(is_group_memory_note("memory/2026-01-02-a-b.md"));
        assert!(!is_group_memory_note("memory/2026-01-02--a.md"));
        assert!(!is_group_memory_note("memory/MEMORY.md"));
        let worker = Actor {
            kind: ActorKind::Worker,
            thread_id: Some("t1"),
            project_id: Some("p"),
        };
        assert!(can_write_memory_document("memory/threads/t1.md", &worker));
        assert!(!can_write_memory_document("memory/threads/t2.md", &worker));
        assert!(!can_write_memory_document("memory/MEMORY.md", &worker));
        assert!(!can_write_memory_document("memory/notes/a.md", &worker));
    }

    #[test]
    fn memory_text_helpers_match_typescript() {
        assert_eq!(
            normalize_memory_note("  Hello, World!! 42 "),
            "hello world 42"
        );
        assert_eq!(
            slugify_memory_title("--Ship on Tuesday!--"),
            "ship-on-tuesday"
        );
        assert_eq!(slugify_memory_title("!!!"), "note");
        assert_eq!(
            slugify_memory_title(&"ab ".repeat(30)),
            "ab-ab-ab-ab-ab-ab-ab-ab-ab-ab-ab-ab-ab-ab-ab-ab"
        );
        assert_eq!(
            memory_note_summary("\n  first line  \nsecond"),
            "first line"
        );
        assert_eq!(sanitize_memory_title("a\nb\t\tc  d"), "a b c d");
        assert_eq!(strip_heading_line("# T\n\nbody"), "\nbody");
        assert_eq!(collapse_blank_runs("a\n\n\n\nb\n\nc\n"), "a\n\nb\n\nc\n");
    }
}
