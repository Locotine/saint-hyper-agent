//! The folder of a project: which ones can be used, and what else changes when it moves
//! (TypeScript `projectRelocation.ts`). See `docs/project-relocation.md`.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{normalize_display_path, sidechat::thread_has_running_turn, RpcError};
use crate::client_access::is_path_within;

fn reject(reason: impl Into<String>) -> RpcError {
    RpcError::with_code(reason, "ORCHESTRATION_COMMAND_REJECTED")
}

/// The real path of an existing folder. A relative one would mean a folder below the server's
/// own, which nobody asked for.
pub(super) fn existing(raw: &str, create_if_missing: bool) -> Result<String, RpcError> {
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(reject(format!("Project path must be an absolute path: {raw}")));
    }
    if create_if_missing && !path.exists() {
        std::fs::create_dir_all(path).map_err(|error| {
            RpcError::new(format!("Failed to create workspace directory: {error}"))
        })?;
    }
    if !path.is_dir() {
        return Err(reject(format!("Project directory does not exist: {raw}")));
    }
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    Ok(normalize_display_path(&real))
}

/// Where `path` is once `old` is at `new`; `None` for a path that is not inside `old`.
fn moved(path: &str, old: &Path, new: &Path) -> Option<PathBuf> {
    let path = Path::new(path);
    if !path.is_absolute() || !is_path_within(old, path) {
        return None;
    }
    // Compared without regard to case on Windows, so counted instead of stripped.
    let below = path.components().skip(old.components().count());
    Some(new.join(below.collect::<PathBuf>()))
}

/// The threads whose own folder moves along from `old` to `new`, with the new one. Refuses while
/// one of the project's threads works, or has a worktree inside the old folder.
pub(super) fn threads_that_move(
    threads: &[Value],
    project_id: &str,
    old: &str,
    new: &str,
) -> Result<Vec<(String, String)>, RpcError> {
    let (old, new) = (Path::new(old), Path::new(new));
    let mut moving = Vec::new();
    for thread in threads.iter().filter(|thread| thread["projectId"] == project_id) {
        if thread_has_running_turn(thread) {
            return Err(reject(
                "Stop active turns and wait for checkpoint restores before changing the project path.",
            ));
        }
        let place = |key: &str| moved(thread[key].as_str()?, old, new);
        // Git keeps absolute paths between a repository and its worktrees.
        if place("worktreePath").or_else(|| place("associatedWorktreePath")).is_some() {
            return Err(reject(
                "This project has linked Git worktrees inside its old folder. Move and repair those worktrees separately before changing the project path.",
            ));
        }
        if let (Some(id), Some(folder)) = (thread["id"].as_str(), place("workingDirectory")) {
            moving.push((id.to_owned(), folder.to_string_lossy().into_owned()));
        }
    }
    Ok(moving)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::{dispatch_command, now_iso, replay_events};
    use super::*;

    #[tokio::test]
    async fn a_moved_project_takes_the_folders_of_its_threads_along() {
        let (state, home) = crate::rpc::features::tests::test_state();
        let home = std::fs::canonicalize(home).unwrap();
        let at = |name: &str| normalize_display_path(&home.join(name));
        for folder in ["new/pkg", "taken"] {
            std::fs::create_dir_all(home.join(folder)).unwrap();
        }
        std::fs::write(home.join("file"), "").unwrap();
        let db = || state.db.as_ref().unwrap().lock().unwrap();
        let now = now_iso();
        for (id, root) in [("p", at("old")), ("other", at("taken"))] {
            db().upsert_project(id, "project", id, &root, None, "[]", false, None, &now, &now)
                .unwrap();
        }
        let thread = |id: &str, worktree: Option<&str>, folder: Option<&str>| {
            let model = r#"{"provider":"codex","model":"m"}"#;
            let mode = if worktree.is_some() { "worktree" } else { "local" };
            db().upsert_thread(
                id, "p", id, model, "full-access", "default", None, worktree, mode, &now, &now,
            )
            .unwrap();
            db().update_thread_meta_patch(
                id, None, None, None, None, Some(folder), None, None, None, None, None, &now,
            )
            .unwrap();
        };
        thread("inside", None, Some(&at("old/pkg")));
        thread("sibling", None, Some(&at("old-2/pkg")));
        thread("root", None, None);
        let change = |id: &str, root: String| {
            let command = json!({ "type": "project.meta.update", "commandId": id,
                "projectId": "p", "workspaceRoot": root });
            dispatch_command(state.clone(), command)
        };
        let root = || db().get_project_json("p").unwrap().unwrap()["workspaceRoot"].clone();

        for (id, bad) in [
            ("relative", "new".to_string()),
            ("missing", at("missing")),
            ("file", at("file")),
            ("taken", at("taken")),
        ] {
            let error = change(id, bad).await.unwrap_err();
            assert_eq!(error.code.as_deref(), Some("ORCHESTRATION_COMMAND_REJECTED"), "{id}");
            assert_eq!(root(), at("old"));
        }
        assert!(!home.join("missing").exists());

        thread("linked", Some(&at("old/.worktrees/a")), None);
        assert!(change("linked", at("new")).await.unwrap_err().message.contains("worktrees"));
        db().soft_delete_thread("linked").unwrap();

        let before = change("rename-nothing", at("old")).await;
        assert!(before.is_err(), "the old folder is gone");
        let done = change("move", at("new/../new")).await.unwrap();
        assert_eq!(root(), at("new"));
        let folder = |id: &str| {
            db().get_thread_json(id).unwrap().unwrap()["workingDirectory"].clone()
        };
        assert_eq!(folder("inside"), at("new/pkg"));
        assert_eq!(folder("sibling"), at("old-2/pkg"));
        assert_eq!(folder("root"), Value::Null);
        let last = done["sequence"].as_i64().unwrap();
        let events = replay_events(&state, last - 2, None).unwrap();
        assert_eq!(events[0]["payload"]["workspaceRoot"], at("new"));
        assert_eq!(events[1]["payload"]["workingDirectory"], at("new/pkg"));
    }
}
