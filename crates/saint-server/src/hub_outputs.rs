//! The files a Hub chat produced (TypeScript `studioOutputs.ts`, `HubOutputReactor.ts` and
//! `studioGeneratedImages.ts`).
//!
//! A Hub folder is rarely a git repository, so its turns have no checkpoint diff, and a script a
//! turn runs reports no file change. The folder is therefore listed before and after each turn,
//! and what changed is kept as a `studio.outputs.captured` activity.

use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};

use serde_json::{json, Value};

use crate::{
    rpc::orchestration::{emit_activity, thread_metadata::is_group_container_kind},
    AppState,
};

const CAPTURED: &str = "studio.outputs.captured";
const BASELINE_TIMEOUT: Duration = Duration::from_secs(5);
/// Files listed for one chat, newest turns first.
const MAX_OUTPUTS: usize = 500;
// A Hub is a content folder; these only guard against, say, a repository cloned into it.
const MAX_SCAN_DEPTH: usize = 8;
const MAX_SCAN_FILES: usize = 4_000;
const MAX_SCAN_ENTRIES: usize = 20_000;
const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;

type Scan = HashMap<String, (Option<SystemTime>, u64)>;

/// Whether a path below the Hub folder is something a chat made, rather than hidden, managed
/// or installed files. Also refuses paths that would leave the folder.
fn is_output(relative: &str) -> bool {
    let segments: Vec<&str> = relative.split('/').collect();
    let first = segments[0].to_lowercase();
    let managed = if segments.len() == 1 {
        matches!(first.as_str(), "agents.md" | "claude.md")
    } else {
        is_managed_folder(&first)
    };
    !managed && segments.iter().all(|segment| is_visible(segment))
}

fn is_managed_folder(name: &str) -> bool {
    matches!(
        name.to_lowercase().as_str(),
        "tmp" | "logs" | "inbox" | "context" | "skills"
    )
}

fn is_visible(segment: &str) -> bool {
    !segment.is_empty()
        && !segment.starts_with('.')
        && !segment.eq_ignore_ascii_case("node_modules")
}

fn scan(root: &Path) -> Scan {
    let mut files = Scan::new();
    let mut folders = vec![(root.to_path_buf(), String::new(), 1)];
    let mut seen = 0;
    while let Some((folder, prefix, depth)) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            if files.len() >= MAX_SCAN_FILES || seen >= MAX_SCAN_ENTRIES {
                return files;
            }
            seen += 1;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let relative = format!("{prefix}{name}");
            // Follows a link to a file; a linked folder is not entered.
            let Ok(meta) = std::fs::metadata(entry.path()) else {
                continue;
            };
            if meta.is_file() && is_output(&relative) {
                files.insert(relative, (meta.modified().ok(), meta.len()));
            } else if meta.is_dir()
                && depth < MAX_SCAN_DEPTH
                && is_visible(&name)
                && !(depth == 1 && is_managed_folder(&name))
                && entry.file_type().is_ok_and(|kind| !kind.is_symlink())
            {
                folders.push((entry.path(), format!("{relative}/"), depth + 1));
            }
        }
    }
    files
}

/// The folder a Hub chat works in; `None` for other chats.
fn hub_folder(state: &AppState, thread_id: &str) -> Option<PathBuf> {
    let db = state.db.as_ref()?.lock().ok()?;
    let thread = db.get_thread_shell_json(thread_id).ok()??;
    let project = db.get_project_json(thread["projectId"].as_str()?).ok()??;
    if !is_group_container_kind(project["kind"].as_str()) {
        return None;
    }
    let folder = [&thread["workingDirectory"], &project["workspaceRoot"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find(|folder| !folder.trim().is_empty())?;
    Some(PathBuf::from(folder))
}

fn captured_payload(paths: &[String]) -> Value {
    let files: Vec<Value> = paths.iter().map(|path| json!({ "path": path })).collect();
    json!({ "itemType": "studio_outputs", "data": { "files": files } })
}

/// What a Hub folder held before a turn.
pub(crate) struct Baseline {
    folder: PathBuf,
    files: Scan,
}

impl Baseline {
    /// `None` when the chat is not in a Hub, or its folder is in a git repository, where the
    /// checkpoint already says which files changed.
    pub async fn take(state: &AppState, thread_id: &str, turn_id: &str) -> Option<Self> {
        let folder = hub_folder(state, thread_id)?;
        if folder.ancestors().any(|dir| dir.join(".git").exists()) {
            return None;
        }
        let listed = folder.clone();
        let scanned = tokio::task::spawn_blocking(move || scan(&listed));
        match tokio::time::timeout(BASELINE_TIMEOUT, scanned).await {
            Ok(Ok(files)) => Some(Self { folder, files }),
            failure => {
                let reason = match failure {
                    Err(_) => format!("did not finish within {}ms", BASELINE_TIMEOUT.as_millis()),
                    Ok(_) => "could not be prepared".to_string(),
                };
                let detail = format!(
                    "The pre-turn Hub baseline {reason}. The turn continued. Hub output \
                     indexing may be unavailable. Checkpoint capture is not applicable to this \
                     workspace."
                );
                emit_activity(
                    state,
                    thread_id,
                    turn_id,
                    "info",
                    "checkpoint.baseline.skipped",
                    "Turn continued without Hub baseline",
                    json!({
                        "detail": detail,
                        "checkpointBaseline": "not-applicable",
                        "studioPreparation": "unavailable",
                    }),
                );
                None
            }
        }
    }

    /// Records the files the turn added or changed, also when it failed or was stopped.
    pub async fn record(self, state: &AppState, thread_id: &str, turn_id: &str) {
        let folder = self.folder;
        let Ok(now) = tokio::task::spawn_blocking(move || scan(&folder)).await else {
            tracing::warn!("Could not list a Hub folder after a turn");
            return;
        };
        let mut changed: Vec<String> = now
            .into_iter()
            .filter(|(path, file)| self.files.get(path) != Some(file))
            .map(|(path, _)| path)
            .collect();
        if changed.is_empty() {
            return;
        }
        changed.sort();
        let (summary, payload) = ("Hub outputs captured", captured_payload(&changed));
        emit_activity(
            state, thread_id, turn_id, "info", CAPTURED, summary, payload,
        );
    }
}

/// `studio.listThreadOutputs`: the files this chat produced that still exist, newest first.
pub(crate) fn list(
    state: &AppState,
    thread_id: &str,
) -> Result<Value, saint_sqlite::SqliteStoreError> {
    let (Some(folder), Some(db)) = (hub_folder(state, thread_id), &state.db) else {
        return Ok(json!({ "entries": [] }));
    };
    let mut candidates = Vec::new();
    {
        let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for checkpoint in db.list_thread_checkpoints_json(thread_id)?.iter().rev() {
            collect_paths(&checkpoint["files"], &mut candidates, 0);
        }
        for payload in db.list_file_change_payloads(thread_id)? {
            let status = payload["status"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase();
            if !matches!(status.as_str(), "failed" | "declined") {
                collect_paths(&payload["data"], &mut candidates, 0);
            }
        }
    }
    let mut seen = HashSet::new();
    let mut entries: Vec<(SystemTime, Value)> = candidates
        .iter()
        .filter_map(|path| relative_to(&folder, path))
        .filter(|path| is_output(path) && seen.insert(path.clone()))
        .take(MAX_OUTPUTS)
        .filter_map(|relative| {
            let path = folder.join(&relative);
            let meta = std::fs::metadata(&path)
                .ok()
                .filter(|meta| meta.is_file())?;
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let at = chrono::DateTime::<chrono::Utc>::from(modified);
            let entry = json!({
                "name": path.file_name()?.to_string_lossy(),
                "relativePath": relative,
                "fullPath": path.to_string_lossy(),
                "modifiedAt": at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            });
            Some((modified, entry))
        })
        .collect();
    entries.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    let entries: Vec<Value> = entries.into_iter().map(|(_, entry)| entry).collect();
    Ok(json!({ "entries": entries }))
}

/// Providers nest the files of a change differently, so only fields named as a path count.
fn collect_paths(value: &Value, paths: &mut Vec<String>, depth: usize) {
    if depth > 6 {
        return;
    }
    match value {
        Value::Array(items) => items
            .iter()
            .for_each(|item| collect_paths(item, paths, depth + 1)),
        Value::Object(fields) => {
            for (key, field) in fields {
                match field.as_str().map(str::trim) {
                    Some(path) if matches!(key.as_str(), "path" | "filePath" | "file_path") => {
                        if !path.is_empty() {
                            paths.push(path.to_string());
                        }
                    }
                    _ => collect_paths(field, paths, depth + 1),
                }
            }
        }
        _ => {}
    }
}

/// `path` below `folder`, with `/` between its parts. `None` when it is anywhere else.
fn relative_to(folder: &Path, path: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let path = Path::new(path);
    let below = if path.is_absolute() {
        path.strip_prefix(folder).ok()?
    } else {
        path
    };
    for part in below.components() {
        match part {
            Component::Normal(part) => parts.push(part.to_str()?.to_string()),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Copies a picture Codex made into the Hub folder of its chat, so it outlives a cleanup of the
/// Codex home, and lists it as an output. Returns the copy, or `None` when the picture stays
/// where it is.
pub(crate) async fn keep_generated_image(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    image: &str,
    codex_home: &Path,
) -> Option<String> {
    let folder = hub_folder(state, thread_id)?;
    let (source, images) = (PathBuf::from(image), codex_home.join("generated_images"));
    let copied = tokio::task::spawn_blocking(move || copy_image(&source, &images, &folder)).await;
    let (relative, copy) = match copied.map_err(std::io::Error::other).and_then(|copy| copy) {
        Ok(copy) => copy,
        Err(error) => {
            tracing::warn!(%error, "Could not copy a generated picture into its Hub");
            return None;
        }
    };
    let mut payload = captured_payload(&[relative]);
    payload["data"]["generatedImage"] = json!({ "sourcePath": image, "fullPath": copy });
    let summary = "Studio outputs captured";
    emit_activity(
        state, thread_id, turn_id, "info", CAPTURED, summary, payload,
    );
    Some(copy)
}

/// The provider names the file, so only a picture that really lies in `images` is copied.
fn copy_image(source: &Path, images: &Path, folder: &Path) -> std::io::Result<(String, String)> {
    let refuse = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, why.to_string());
    let source = std::fs::canonicalize(source)?;
    let meta = std::fs::metadata(&source)?;
    if !crate::client_access::is_supported_local_image_path(&source)
        || !source.starts_with(std::fs::canonicalize(images)?)
        || !meta.is_file()
        || meta.len() > MAX_IMAGE_BYTES
    {
        return Err(refuse("not a picture from the Codex home"));
    }
    let bytes = std::fs::read(&source)?;
    let target = folder.join("Outbox").join("Images");
    std::fs::create_dir_all(&target)?;
    // Written under a hidden name first: a listing never sees half a picture.
    let hidden = target.join(format!(".tmp-generated-image-{}", uuid::Uuid::new_v4()));
    let written = std::fs::write(&hidden, &bytes);
    let claimed = written.and_then(|()| {
        let day = chrono::Utc::now().format("%Y-%m-%d");
        let extension = source.extension().unwrap_or_default().to_string_lossy();
        for number in 1..=10_000 {
            let suffix = match number {
                1 => String::new(),
                _ => format!("-{number}"),
            };
            let extension = extension.to_lowercase();
            let name = format!("{day}_generated-image{suffix}.{extension}");
            let path = target.join(&name);
            // A link never replaces a file that is there. The same picture is not kept twice.
            match std::fs::hard_link(&hidden, &path) {
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if std::fs::read(&path).is_ok_and(|there| there == bytes) {
                        return Ok((name, path));
                    }
                }
                Err(error) => return Err(error),
                Ok(()) => return Ok((name, path)),
            }
        }
        Err(refuse("too many pictures of the same day"))
    });
    let _ = std::fs::remove_file(&hidden);
    let (name, path) = claimed?;
    Ok((
        format!("Outbox/Images/{name}"),
        path.to_string_lossy().into_owned(),
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::rpc::orchestration::claude_live::tests::{provider_fixture, Fixture, THREAD};

    fn hub(script: &str) -> (Fixture, PathBuf) {
        let f = provider_fixture("codex", "gpt", script, "full-access");
        let folder = f.root.join("ws");
        f.use_hub(&folder);
        (f, folder)
    }

    fn names(f: &Fixture) -> Vec<String> {
        let listed = list(&f.state, THREAD).unwrap();
        let entries = listed["entries"].as_array().unwrap().iter();
        let mut names: Vec<String> = entries
            .map(|entry| entry["relativePath"].as_str().unwrap().to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn only_produced_files_count() {
        for path in ["a.md", "Outbox/Content/a.pdf", "notes/logs/a.txt"] {
            assert!(is_output(path), "{path}");
        }
        for path in [
            "AGENTS.md",
            "tmp/a",
            "Logs/a",
            "x/.git/a",
            ".DS_Store",
            "x/node_modules/a",
            "../a",
            "x//a",
            "",
        ] {
            assert!(!is_output(path), "{path}");
        }
        let folder = Path::new("/hub");
        assert_eq!(relative_to(folder, "/hub/x/../a.md").unwrap(), "a.md");
        assert_eq!(relative_to(folder, "./x/a.md").unwrap(), "x/a.md");
        for path in ["/other/a", "../a", "x/../../a", "/hub"] {
            assert!(relative_to(folder, path).is_none(), "{path}");
        }
    }

    #[tokio::test]
    async fn a_turn_lists_what_it_changed() {
        let (f, folder) = hub("#!/bin/sh\n");
        let write = |name: &str, text: &str| {
            let path = folder.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("old.md", "old");
        write("edited.md", "one");
        let before = Baseline::take(&f.state, THREAD, "t-1").await.unwrap();
        write("edited.md", "one two");
        write("Outbox/Content/new.md", "new");
        write("tmp/script.py", "x");
        before.record(&f.state, THREAD, "t-1").await;
        assert_eq!(names(&f), ["Outbox/Content/new.md", "edited.md"]);

        // A file that is gone is no longer listed; a failed change never was.
        std::fs::remove_file(folder.join("edited.md")).unwrap();
        for (status, path) in [("failed", "old.md"), ("completed", "Outbox/Content/new.md")] {
            let payload = json!({
                "itemType": "file_change", "status": status, "data": { "item": { "path": path } },
            });
            emit_activity(
                &f.state,
                THREAD,
                "t-1",
                "tool",
                "tool.completed",
                "Edit",
                payload,
            );
        }
        assert_eq!(names(&f), ["Outbox/Content/new.md"]);

        // Nothing changed: no row.
        let before = Baseline::take(&f.state, THREAD, "t-2").await.unwrap();
        before.record(&f.state, THREAD, "t-2").await;
        assert_eq!(f.payloads(CAPTURED).len(), 1);

        // In a repository the checkpoint knows better.
        std::fs::create_dir(folder.join(".git")).unwrap();
        assert!(Baseline::take(&f.state, THREAD, "t-3").await.is_none());
    }

    #[tokio::test]
    async fn a_whole_turn_records_its_files() {
        let f = crate::rpc::orchestration::claude_live::tests::fixture();
        f.use_hub(&f.root.join("ws"));
        f.send("save-file", json!({})).await;
        f.wait("the turn", |f| f.turns_completed() == 1).await;
        assert_eq!(names(&f), ["made.md"]);
    }

    #[tokio::test]
    async fn a_generated_picture_moves_into_the_hub() {
        let (f, folder) = hub("#!/bin/sh\n");
        let home = f.root.join("codex");
        let images = home.join("generated_images");
        std::fs::create_dir_all(&images).unwrap();
        let keep = |path: PathBuf| {
            let (state, home) = (f.state.clone(), home.clone());
            async move {
                keep_generated_image(&state, THREAD, "t-1", path.to_str().unwrap(), &home).await
            }
        };
        std::fs::write(images.join("a.PNG"), "a").unwrap();
        std::fs::write(images.join("b.png"), "b").unwrap();
        let first = keep(images.join("a.PNG")).await.unwrap();
        assert!(first.starts_with(folder.to_str().unwrap()));
        assert_eq!(keep(images.join("a.PNG")).await.unwrap(), first);
        let second = keep(images.join("b.png")).await.unwrap();
        assert!(second.ends_with("_generated-image-2.png"));
        assert_eq!(std::fs::read(&second).unwrap(), b"b");
        assert_eq!(names(&f).len(), 2);

        // Nothing outside the Codex home is copied, also not through a link.
        let secret = home.join("secret.png");
        std::fs::write(&secret, "s").unwrap();
        std::os::unix::fs::symlink(&secret, images.join("link.png")).unwrap();
        assert!(keep(secret).await.is_none());
        assert!(keep(images.join("link.png")).await.is_none());
        let kept = std::fs::read_dir(folder.join("Outbox/Images")).unwrap();
        assert_eq!(kept.count(), 2);
    }
}
