//! Keeps a thread's branch, worktree and pull request true after its turns (TypeScript
//! `ThreadGitMetadataReactor.ts` and `threadGitMetadata.ts`).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use serde_json::{json, Map, Value};

use crate::{managed_worktrees::is_temporary_worktree_branch, AppState};

/// The checkouts that running turns work in.
#[derive(Default)]
pub(crate) struct TurnCheckouts {
    /// By folder: each running turn, and whether it ever shared the folder with another one.
    turns: Mutex<HashMap<PathBuf, HashMap<String, bool>>>,
    /// The newest look at each thread; older ones that are still under way are dropped.
    latest: Mutex<HashMap<String, u64>>,
    /// Held while a revert replaces files. A turn that starts waits for it.
    pub reverting: tokio::sync::Mutex<()>,
}

impl TurnCheckouts {
    /// The folders that running turns work in.
    pub fn folders(&self) -> Vec<PathBuf> {
        lock(&self.turns).keys().cloned().collect()
    }

    #[cfg(test)]
    #[cfg_attr(windows, allow(dead_code))]
    pub fn hold_folder(&self, folder: &Path, turn_id: &str) {
        let mut turns = lock(&self.turns);
        let here = turns.entry(folder.to_path_buf()).or_default();
        here.insert(turn_id.to_string(), false);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One running turn's hold on its checkout.
pub(crate) struct TurnCheckout {
    state: Arc<AppState>,
    thread_id: String,
    turn_id: String,
    cwd: PathBuf,
    /// The thread has a worktree of its own.
    dedicated: bool,
}

impl Drop for TurnCheckout {
    fn drop(&mut self) {
        let mut turns = lock(&self.state.turn_checkouts.turns);
        if let Some(here) = turns.get_mut(&self.cwd) {
            here.remove(&self.turn_id);
            if here.is_empty() {
                turns.remove(&self.cwd);
            }
        }
    }
}

/// What git said about a thread's checkout.
struct Observed {
    token: u64,
    /// The thread's branch when git was asked.
    expected_branch: Value,
    branch: Option<String>,
}

pub(crate) fn thread_shell(state: &AppState, thread_id: &str) -> Option<Value> {
    let db = state.db.as_ref()?.lock().ok()?;
    db.get_thread_shell_json(thread_id).ok().flatten()
}

impl TurnCheckout {
    pub fn hold(
        state: &Arc<AppState>,
        thread_id: &str,
        turn_id: &str,
        cwd: Option<&str>,
    ) -> Option<Self> {
        let thread = thread_shell(state, thread_id)?;
        let held = Self {
            state: state.clone(),
            thread_id: thread_id.to_string(),
            turn_id: turn_id.to_string(),
            cwd: PathBuf::from(cwd?),
            dedicated: thread["worktreePath"].is_string(),
        };
        let mut turns = lock(&state.turn_checkouts.turns);
        let here = turns.entry(held.cwd.clone()).or_default();
        let shared = !held.dedicated && !here.is_empty();
        if shared {
            here.values_mut().for_each(|shared| *shared = true);
        }
        here.insert(held.turn_id.clone(), shared);
        drop(turns);
        Some(held)
    }

    /// Whether what git says is this thread's doing: other turns move a shared checkout too.
    fn owned(&self) -> bool {
        let turns = lock(&self.state.turn_checkouts.turns);
        let here = turns.get(&self.cwd);
        self.dedicated
            || here.is_some_and(|here| here.len() == 1 && here.get(&self.turn_id) == Some(&false))
    }

    /// Reads the checkout now and updates the thread once its pull request is known.
    /// `changed_in` is the folder a change was reported for.
    pub async fn refresh(&self, changed_in: Option<&str>) {
        if changed_in.is_some_and(|cwd| Path::new(cwd) != self.cwd) || !self.owned() {
            return;
        }
        let Some(thread) = thread_shell(&self.state, &self.thread_id) else {
            return;
        };
        if thread["worktreePath"].is_string() != self.dedicated {
            return;
        }
        let cwd = self.cwd.clone();
        let branch = tokio::task::spawn_blocking(move || saint_git::git_current_branch(&cwd)).await;
        let Ok(Ok(branch)) = branch else {
            return;
        };
        let token = {
            let mut latest = lock(&self.state.turn_checkouts.latest);
            let token = latest.entry(self.thread_id.clone()).or_default();
            *token += 1;
            *token
        };
        let observed = Observed {
            token,
            expected_branch: thread["branch"].clone(),
            branch,
        };
        let worktree = self.dedicated.then(|| self.cwd.clone());
        let (state, thread_id, cwd) =
            (self.state.clone(), self.thread_id.clone(), self.cwd.clone());
        tokio::spawn(async move {
            let pull_request = match &observed.branch {
                Some(_) => {
                    crate::rpc::projects_and_git::pull_request_of_checkout(&state, &cwd).await
                }
                None => Some(Value::Null),
            };
            apply(&state, &thread_id, &observed, pull_request, worktree);
        });
    }
}

fn apply(
    state: &Arc<AppState>,
    thread_id: &str,
    observed: &Observed,
    pull_request: Option<Value>,
    worktree: Option<PathBuf>,
) {
    if lock(&state.turn_checkouts.latest).get(thread_id) != Some(&observed.token) {
        return;
    }
    let Some(thread) = thread_shell(state, thread_id) else {
        return;
    };
    // The user moved the thread elsewhere meanwhile.
    if thread["branch"] != observed.expected_branch && thread["branch"] != json!(observed.branch) {
        return;
    }
    let Some(mut patch) = patch(
        &thread,
        observed.branch.as_deref(),
        pull_request,
        worktree.as_deref(),
    ) else {
        return;
    };
    patch.insert("type".into(), json!("thread.meta.update"));
    patch.insert("threadId".into(), json!(thread_id));
    let command_id = format!("server:thread-git-metadata:{}", uuid::Uuid::new_v4());
    let updated = crate::rpc::orchestration::apply_thread_meta_update(
        state,
        &Value::Object(patch),
        Some(&command_id),
        &crate::rpc::orchestration::now_iso(),
    );
    if let Err(error) = updated {
        tracing::warn!(thread_id, error = %error.message, "thread git metadata was not updated");
    }
}

fn same_pull_request(left: &Value, right: &Value) -> bool {
    let known = |pr: &Value, key: &str| match (key, &pr[key]) {
        ("isDraft", Value::Null) => json!(false),
        ("mergeability", Value::Null) => json!("unknown"),
        (_, value) => value.clone(),
    };
    left.is_null() == right.is_null()
        && [
            "number",
            "title",
            "url",
            "baseBranch",
            "headBranch",
            "state",
            "isDraft",
            "mergeability",
            "additions",
            "deletions",
            "changedFiles",
        ]
        .iter()
        .all(|key| known(left, key) == known(right, key))
}

/// What changes on the thread. `pull_request` is the one of the observed branch: `None` when it
/// could not be asked for, null when there is none.
fn patch(
    thread: &Value,
    branch: Option<&str>,
    pull_request: Option<Value>,
    worktree: Option<&Path>,
) -> Option<Map<String, Value>> {
    let current = thread["branch"].as_str();
    // A worktree carries a placeholder branch for a moment while it is set up.
    if current.is_some_and(|current| !is_temporary_worktree_branch(current))
        && branch.is_some_and(is_temporary_worktree_branch)
    {
        return None;
    }
    let mut patch = Map::new();
    let moved = current != branch;
    if moved {
        patch.insert("branch".into(), json!(branch));
    }
    let known = &thread["lastKnownPr"];
    let next = match (worktree, pull_request) {
        // A shared checkout moves for reasons of its own, so finding none proves nothing.
        (None, found) => found.filter(|found| !found.is_null()),
        (Some(_), _) if branch.is_none() => Some(Value::Null),
        (Some(_), Some(found)) => Some(found),
        (Some(_), None) => moved.then_some(Value::Null),
    };
    if let Some(next) = next.filter(|next| !same_pull_request(known, next)) {
        patch.insert("lastKnownPr".into(), next);
    }
    if let Some(cwd) = worktree {
        let cwd = cwd.to_string_lossy();
        if thread["associatedWorktreePath"] != *cwd {
            patch.insert("associatedWorktreePath".into(), json!(cwd));
        }
        if branch.is_some() && thread["associatedWorktreeBranch"].as_str() != branch {
            patch.insert("associatedWorktreeBranch".into(), json!(branch));
            patch.insert("associatedWorktreeRef".into(), json!(branch));
        }
    }
    (!patch.is_empty()).then_some(patch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patched(
        thread: Value,
        branch: Option<&str>,
        pr: Option<Value>,
        worktree: Option<&str>,
    ) -> Value {
        let patch = patch(&thread, branch, pr, worktree.map(Path::new));
        patch.map_or(Value::Null, Value::Object)
    }

    #[test]
    fn a_worktree_follows_its_branch_and_drops_a_pull_request_of_another() {
        let thread = json!({ "branch": "a", "lastKnownPr": { "number": 1, "state": "open" },
            "associatedWorktreePath": "/w", "associatedWorktreeBranch": "a" });
        assert_eq!(
            patched(thread.clone(), Some("b"), None, Some("/w")),
            json!({ "branch": "b", "lastKnownPr": null, "associatedWorktreeBranch": "b",
                "associatedWorktreeRef": "b" })
        );
        // The same branch keeps its pull request while it cannot be asked for.
        assert_eq!(
            patched(thread.clone(), Some("a"), None, Some("/w")),
            Value::Null
        );
        assert_eq!(
            patched(thread.clone(), Some("a"), Some(Value::Null), Some("/w")),
            json!({ "lastKnownPr": null })
        );
        assert_eq!(
            patched(thread, Some("saint/0123abcd"), None, Some("/w")),
            Value::Null
        );
    }

    #[test]
    fn a_shared_checkout_never_clears_a_pull_request() {
        let thread = json!({ "branch": "a", "lastKnownPr": { "number": 1, "isDraft": false } });
        let gone = patched(thread.clone(), Some("a"), Some(Value::Null), None);
        assert_eq!(gone, Value::Null);
        let same = patched(
            thread.clone(),
            Some("a"),
            Some(json!({ "number": 1 })),
            None,
        );
        assert_eq!(same, Value::Null);
        assert_eq!(
            patched(thread, Some("b"), Some(json!({ "number": 2 })), None),
            json!({ "branch": "b", "lastKnownPr": { "number": 2 } })
        );
    }
}
