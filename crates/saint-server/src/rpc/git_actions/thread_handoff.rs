//! `git.handoffThread`: moves a thread between the project's checkout and a worktree
//! (TypeScript `GitManager.handoffThread`).
//!
//! Uncommitted work travels in a stash, never as copied files: a change that does not fit is
//! reported and everything goes back to where it was, so neither side is overwritten.
use saint_git::GitError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

use crate::{managed_worktrees, rpc::projects_and_git::default_worktree_path};

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::rpc) struct Request {
    pub cwd: String,
    pub to_local: bool,
    pub current_branch: Option<String>,
    pub worktree_path: Option<String>,
    pub associated_path: Option<String>,
    pub associated_branch: Option<String>,
    pub associated_ref: Option<String>,
    pub preferred_local_branch: Option<String>,
    pub preferred_base: Option<String>,
    pub preferred_name: Option<String>,
}

/// What a handoff is about to do, written down before its first step. The next server can then
/// make good a handoff that this one did not live to finish.
#[derive(Clone, Serialize, Deserialize)]
pub(in crate::rpc) struct Journal {
    request: Request,
    /// Where Local was.
    local_branch: Option<String>,
    local_head: Option<String>,
    /// The worktree that is left or entered, and where it was.
    path: String,
    branch: Option<String>,
    head: Option<String>,
    /// What Local shows after a handoff to it.
    target: Option<String>,
    /// The worktree was there before a handoff into it.
    existed: bool,
    /// Git had finished making the worktree.
    made: bool,
    local_stash: String,
    thread_stash: String,
}

type Note<'a> = &'a dyn Fn(&Journal) -> Result<(), String>;

fn stash_name(label: &str) -> String {
    format!("saint {label} {}", uuid::Uuid::new_v4())
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    saint_git::run_git_with_env(cwd, args, None)
        .map(|out| out.trim().to_string())
        .map_err(|error| match error {
            GitError::CommandFailed { stderr, .. } if !stderr.is_empty() => stderr,
            other => other.to_string(),
        })
}

fn head(cwd: &Path) -> Option<String> {
    saint_git::git_current_head_sha(cwd)
}

fn branch(cwd: &Path) -> Result<Option<String>, String> {
    saint_git::git_current_branch(cwd).map_err(|error| error.to_string())
}

/// Puts the uncommitted work of `cwd` away as `name`. `None` when there is none.
fn stash(cwd: &Path, name: &str) -> Result<Option<String>, String> {
    let status = saint_git::git_status(cwd).map_err(|error| error.to_string())?;
    if status.entries.is_empty() {
        return Ok(None);
    }
    let latest = || git(cwd, &["rev-parse", "--verify", "--quiet", "refs/stash"]).ok();
    let before = latest();
    git(cwd, &["stash", "push", "--include-untracked", "-m", name])?;
    match latest() {
        after if after == before => {
            Err("Git did not create a stash entry while preparing the thread handoff.".into())
        }
        after => Ok(after),
    }
}

/// Applies a stash by its commit and drops its entry. On a conflict the entry stays.
fn unstash(cwd: &Path, stash: Option<&str>) -> Result<(), String> {
    let Some(stash) = stash else { return Ok(()) };
    git(cwd, &["stash", "apply", "--index", stash])?;
    let entries = git(cwd, &["stash", "list", "--format=%H"]).unwrap_or_default();
    if let Some(index) = entries.lines().position(|entry| entry.trim() == stash) {
        if let Err(error) = git(cwd, &["stash", "drop", &format!("stash@{{{index}}}")]) {
            tracing::warn!(%error, "Could not drop the stash entry of a thread handoff");
        }
    }
    Ok(())
}

/// Sentences that say how much of a failed handoff was undone.
#[derive(Default)]
struct Recovery(Vec<String>);

impl Recovery {
    fn say(&mut self, done: bool, yes: &str, no: &str) {
        self.0.push(if done { yes } else { no }.to_string());
    }

    fn note(&mut self, problem: Result<(), String>, kept: &str) -> bool {
        let Err(problem) = problem else { return true };
        self.0.push(format!("{problem}\n{kept}"));
        false
    }

    fn after(self, message: &str) -> String {
        format!("{message} {}", self.0.join(" ")).trim().to_string()
    }
}

/// Where the project's checkout was before the handoff.
struct Local<'a> {
    cwd: &'a Path,
    branch: Option<String>,
    head: Option<String>,
}

impl Local<'_> {
    /// Checks the original branch or commit out again and gives back what was put away.
    fn restore(&self, stash: Option<&str>, recovery: &mut Recovery) {
        let now = branch(self.cwd).ok().flatten();
        let back = match (&self.branch, &self.head) {
            (Some(wanted), _) if now.as_ref() == Some(wanted) => Ok(()),
            (Some(wanted), _) => {
                // What a stash that did not fit left behind belongs to the stash, which is kept.
                git(self.cwd, &["reset", "--hard"])
                    .and_then(|_| git(self.cwd, &["checkout", wanted]))
                    .map(drop)
            }
            (None, Some(commit)) if now.is_none() && head(self.cwd).as_ref() == Some(commit) => {
                Ok(())
            }
            (None, Some(commit)) => git(self.cwd, &["reset", "--hard"])
                .and_then(|_| git(self.cwd, &["checkout", "--detach", commit]))
                .map(drop),
            (None, None) => Err("Local has no commit to return to.".into()),
        };
        let place = self.branch.as_deref().unwrap_or("its previous commit");
        let back = recovery.note(
            back.map_err(|error| format!("Local could not be returned to '{place}': {error}")),
            "",
        );
        recovery.say(
            back,
            "Local checkout was restored.",
            "Local checkout could not be fully restored automatically.",
        );
        let kept = "The local stash entry was kept for recovery.";
        let returned = recovery.note(unstash(self.cwd, stash), kept);
        recovery.say(
            returned,
            "Previous local changes were restored.",
            "Previous local changes remain in the Git stash. Run `git stash list` in Local to recover them.",
        );
    }
}

/// The worktree a thread leaves, so that it can be made again.
struct Left<'a> {
    path: &'a str,
    branch: Option<String>,
    head: Option<String>,
    stash: Option<String>,
}

impl Left<'_> {
    fn restore(&self, cwd: &Path, recovery: &mut Recovery) {
        let made = match (&self.branch, &self.head) {
            (Some(branch), _) => {
                saint_git::git_create_worktree(cwd, self.path, branch, false, None).map(drop)
            }
            (None, Some(commit)) => {
                saint_git::git_create_detached_worktree(cwd, self.path, commit, None, None)
                    .map(drop)
            }
            (None, None) => Err(GitError::CommandFailed {
                code: None,
                stderr: "no commit is known".into(),
            }),
        };
        let made = made.is_ok();
        recovery.say(
            made,
            "The original worktree was recreated.",
            "The original worktree could not be recreated automatically.",
        );
        let kept = "The worktree stash entry was kept for recovery.";
        let returned = if made {
            recovery.note(unstash(Path::new(self.path), self.stash.as_deref()), kept)
        } else {
            self.stash.is_none()
        };
        recovery.say(
            returned,
            "The thread changes were restored to that worktree.",
            "The thread changes remain in the Git stash.",
        );
    }
}

/// Moves the thread. Runs git, so call it on a blocking thread.
pub(in crate::rpc) fn run(
    request: &Request,
    worktrees_dir: &Path,
    note: Note,
) -> Result<Value, String> {
    let done = if request.to_local {
        to_local(request, note)
    } else {
        to_worktree(request, worktrees_dir, note)
    };
    done.map_err(|detail| format!("Git manager failed in handoffThread: {detail}"))
}

fn to_local(request: &Request, note: Note) -> Result<Value, String> {
    let cwd = Path::new(&request.cwd);
    let path = request.worktree_path.as_deref().ok_or(
        "Cannot hand off to Local because this thread does not have a materialized worktree.",
    )?;
    let worktree = Path::new(path);
    let commit = head(worktree);
    // The branch the worktree is on now comes first: the agent may have made another one.
    let on = branch(worktree)?;
    let target = on
        .clone()
        .or_else(|| request.current_branch.clone())
        .or_else(|| request.associated_branch.clone())
        .or_else(|| request.preferred_local_branch.clone());
    if target.is_none() && commit.is_none() {
        return Err("Cannot hand off to Local because the worktree thread does not have a recoverable HEAD reference.".into());
    }
    // A commit the agent made on a detached HEAD lives only on the worktree's HEAD; removing the
    // worktree below would orphan it (recoverable only by its hash). If the branch we are about
    // to check out does not already contain that commit, create a rescue branch at it and hand
    // off onto that branch, so committed work is never silently lost.
    let target = match (&on, &commit) {
        (None, Some(commit)) => {
            let contained = target.as_deref().is_some_and(|branch| {
                git(worktree, &["merge-base", "--is-ancestor", commit.as_str(), branch]).is_ok()
            });
            if contained {
                target
            } else {
                let name = format!("saint/rescued-{}", &commit[..commit.len().min(8)]);
                // Without it the commits would go with the worktree, so nothing moves.
                git(worktree, &["branch", "--force", name.as_str(), commit.as_str()]).map_err(
                    |error| format!("The worktree has commits without a branch, and they could not be given one: {error}"),
                )?;
                Some(name)
            }
        }
        _ => target,
    };
    let local = Local {
        cwd,
        branch: branch(cwd)?,
        head: head(cwd),
    };

    let top = git(cwd, &["rev-parse", "--show-toplevel"])?;
    let ignored = managed_worktrees::ignored_files_only_here(worktree, Path::new(&top))?;
    if !ignored.is_empty() {
        return Err(format!(
            "The worktree has files that Git ignores and Local does not have the same, and they would be deleted with it: {}. Copy or delete them first. Nothing was moved.",
            ignored.join(", ")
        ));
    }
    let journal = Journal {
        request: request.clone(),
        local_branch: local.branch.clone(),
        local_head: local.head.clone(),
        path: path.to_string(),
        branch: on.clone(),
        head: commit.clone(),
        target: target.clone(),
        existed: true,
        made: true,
        local_stash: stash_name("preserve local handoff"),
        thread_stash: stash_name("handoff to local"),
    };
    note(&journal)?;

    let kept = stash(cwd, &journal.local_stash)?;
    let give_back = |error: String| match unstash(cwd, kept.as_deref()) {
        Ok(()) => error,
        Err(problem) => format!("{error} Your local changes remain in the Git stash: {problem}"),
    };
    let moved = stash(worktree, &journal.thread_stash).map_err(give_back)?;
    let left = Left {
        path,
        branch: on,
        head: commit.clone(),
        stash: moved.clone(),
    };
    if let Err(error) = managed_worktrees::remove_worktree(cwd, path, false, false) {
        let error = match unstash(worktree, moved.as_deref()) {
            Ok(()) => error,
            Err(problem) => format!("{error} The thread changes remain in the Git stash: {problem}"),
        };
        return Err(give_back(error));
    }

    let undo = |error: &str| {
        let mut recovery = Recovery::default();
        // The branch has to be free before the worktree can have it again.
        local.restore(kept.as_deref(), &mut recovery);
        left.restore(cwd, &mut recovery);
        recovery.after(error)
    };
    let switched = match (&target, &commit) {
        (Some(target), _) if local.branch.as_ref() == Some(target) => Ok(String::new()),
        (Some(target), _) => git(cwd, &["checkout", target]),
        (None, Some(commit)) => git(cwd, &["checkout", "--detach", commit]),
        (None, None) => Ok(String::new()),
    };
    switched.map_err(|error| undo(&error))?;
    if let Err(error) = unstash(cwd, moved.as_deref()) {
        // A stash that did not fit leaves its half behind, also on the branch Local was on.
        if let Err(problem) = git(cwd, &["reset", "--hard"]) {
            tracing::warn!(%problem, "Could not clean up a handoff that did not fit");
        }
        return Err(undo(&format!(
            "{error} The handoff was rolled back so the thread stays in its worktree."
        )));
    }
    let conflict = unstash(cwd, kept.as_deref()).err();
    let place = target.as_ref().map_or_else(
        || "local checkout in detached HEAD".to_string(),
        |target| format!("main local checkout on '{target}'"),
    );
    let message = match (&conflict, moved.is_some(), kept.is_some()) {
        (Some(problem), ..) => {
            format!("{problem}\nYour previous local stash entry was kept for recovery.")
        }
        (None, true, true) => format!("Moved the thread back to the {place}, carried its uncommitted work over, and restored your previous local changes."),
        (None, true, false) => {
            format!("Moved the thread back to the {place} and carried its uncommitted work over.")
        }
        (None, false, true) => {
            format!("Moved the thread back to the {place} and restored your previous local changes.")
        }
        (None, false, false) => format!("Moved the thread back to the {place}."),
    };
    let transferred = moved.is_some() || kept.is_some();
    Ok(now_local(
        &journal,
        transferred,
        conflict.is_some(),
        &message,
    ))
}

fn now_local(journal: &Journal, transferred: bool, conflict: bool, message: &str) -> Value {
    let Journal {
        request,
        target,
        head,
        path,
        ..
    } = journal;
    let associated_branch = request.associated_branch.as_ref().or(target.as_ref());
    json!({
        "targetMode": "local",
        "branch": target,
        "worktreePath": null,
        "associatedWorktreePath": request.associated_path.as_ref().unwrap_or(path),
        "associatedWorktreeBranch": associated_branch,
        "associatedWorktreeRef": request.associated_ref.as_ref().or(head.as_ref()).or(associated_branch),
        "changesTransferred": transferred,
        "conflictsDetected": conflict,
        "message": message,
    })
}

fn now_in_worktree(path: &str, transferred: bool, message: &str) -> Result<Value, String> {
    let folder = Path::new(path);
    let on = branch(folder)?;
    Ok(json!({
        "targetMode": "worktree",
        "branch": on,
        "worktreePath": path,
        "associatedWorktreePath": path,
        "associatedWorktreeBranch": on,
        "associatedWorktreeRef": head(folder),
        "changesTransferred": transferred,
        "conflictsDetected": false,
        "message": message,
    }))
}

/// A branch Local can show while `taken` is checked out in the worktree.
fn free_branch(cwd: &Path, taken: &str) -> Option<String> {
    let mut free = saint_git::git_list_branches_detailed(cwd).ok()?;
    free.retain(|one| !one.is_remote && one.name != taken && one.worktree_path.is_none());
    let default = free.iter().position(|one| one.is_default).unwrap_or(0);
    (default < free.len()).then(|| free.swap_remove(default).name)
}

/// The folder the thread moves into, and whether a worktree is there already.
fn place(request: &Request, worktrees_dir: &Path) -> (String, bool) {
    let named = |name: &str| default_worktree_path(worktrees_dir, Path::new(&request.cwd), name);
    if let Some(name) = request.preferred_name.as_deref() {
        return (named(name), false);
    }
    match &request.associated_path {
        Some(path) => (path.clone(), Path::new(path).is_dir()),
        None => (
            named(request.associated_branch.as_deref().unwrap_or("thread")),
            false,
        ),
    }
}

/// Makes the worktree at `path`.
fn worktree(request: &Request, path: &str, base: Option<&str>) -> Result<(), String> {
    let cwd = Path::new(&request.cwd);
    let failed = |error: GitError| error.to_string();
    let folder = |path: &str| -> Result<(), String> {
        let Some(parent) = Path::new(path).parent() else {
            return Ok(());
        };
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create {}: {error}", parent.display()))
    };
    if let Some(name) = request.preferred_name.as_deref() {
        let base = base.ok_or("Select a base branch before creating a new worktree.")?;
        folder(path)?;
        saint_git::git_create_worktree(cwd, path, name, true, Some(base)).map_err(failed)?;
        return Ok(());
    }
    let wanted = request.associated_branch.as_deref();
    folder(path)?;
    // A worktree whose folder was deleted by hand still holds its branch.
    git(cwd, &["worktree", "prune"])?;
    let exists = |name: &str| {
        let name = format!("refs/heads/{name}");
        git(cwd, &["show-ref", "--verify", "--quiet", &name]).is_ok()
    };
    let made = match (wanted, base) {
        (Some(branch), _) if exists(branch) => {
            saint_git::git_create_worktree(cwd, path, branch, false, None)
        }
        (Some(branch), Some(base)) => {
            let start = request.associated_ref.as_deref().filter(|commit| {
                git(cwd, &["cat-file", "-e", &format!("{commit}^{{commit}}")]).is_ok()
            });
            saint_git::git_create_worktree(cwd, path, branch, true, Some(start.unwrap_or(base)))
        }
        (branch, base) => {
            let start = request.associated_ref.as_deref().or(branch).or(base);
            let start = start
                .ok_or("Select a base branch before handing off this thread to a worktree.")?;
            saint_git::git_create_detached_worktree(cwd, path, start, None, None)
        }
    };
    made.map(drop).map_err(failed)
}

fn to_worktree(request: &Request, worktrees_dir: &Path, note: Note) -> Result<Value, String> {
    let cwd = Path::new(&request.cwd);
    let associated = request.associated_path.is_some()
        || request.associated_branch.is_some()
        || request.associated_ref.is_some();
    if request.preferred_name.is_none() && !associated {
        return Err("Cannot hand off to a worktree because no worktree target is available.".into());
    }
    let local = Local {
        cwd,
        branch: branch(cwd)?,
        head: head(cwd),
    };
    let base = request
        .preferred_base
        .clone()
        .or_else(|| local.branch.clone())
        .or_else(|| request.current_branch.clone());

    let (path, existed) = place(request, worktrees_dir);
    let mut journal = Journal {
        request: request.clone(),
        local_branch: local.branch.clone(),
        local_head: local.head.clone(),
        path: path.clone(),
        branch: None,
        head: None,
        target: None,
        existed,
        made: existed,
        local_stash: String::new(),
        thread_stash: stash_name("handoff to worktree"),
    };
    note(&journal)?;
    let moved = stash(cwd, &journal.thread_stash)?;
    let undo = |error: &str| {
        let mut recovery = Recovery::default();
        local.restore(moved.as_deref(), &mut recovery);
        recovery.after(error)
    };
    // Git gives a branch to one checkout only, so Local steps aside.
    let mut shown = local.branch.clone();
    let wanted = request.associated_branch.as_ref();
    let taken = wanted.filter(|_| request.preferred_name.is_none() && shown.as_ref() == wanted);
    if let Some(taken) = taken {
        shown = free_branch(cwd, taken);
        let stepped = match (&shown, &local.head) {
            (Some(free), _) => git(cwd, &["checkout", free]),
            (None, Some(commit)) => git(cwd, &["checkout", "--detach", commit]),
            (None, None) => Err(format!("Cannot hand off '{taken}' to a worktree because there is no recoverable local HEAD reference available.")),
        };
        stepped.map_err(|error| undo(&error))?;
    }
    if !existed {
        worktree(request, &path, base.as_deref()).map_err(|error| undo(&error))?;
        journal.made = true;
        if let Err(error) = note(&journal) {
            tracing::warn!(%error, "Could not record the worktree of a handoff");
        }
    }
    let folder = Path::new(&path);
    if let Err(error) = unstash(folder, moved.as_deref()) {
        let mut recovery = Recovery::default();
        // A worktree that was there before keeps what it holds.
        if !existed {
            let removed = managed_worktrees::remove_worktree(cwd, &path, true, false);
            recovery.say(
                removed.is_ok(),
                "The new worktree was removed.",
                "The new worktree could not be removed automatically.",
            );
        }
        local.restore(moved.as_deref(), &mut recovery);
        return Err(recovery.after(&error));
    }

    let summary = match (&shown, taken) {
        (Some(free), Some(_)) => {
            format!("The thread moved into its worktree and Local returned to '{free}'.")
        }
        (None, Some(_)) => {
            "The thread moved into its worktree and Local returned to a detached HEAD.".to_string()
        }
        _ => "The thread moved into its worktree.".to_string(),
    };
    let message = if moved.is_some() {
        format!("{summary} Uncommitted local changes were carried over.")
    } else {
        summary
    };
    now_in_worktree(&path, moved.is_some(), &message)
}

/// How a handoff that a server did not live to finish was made good.
pub(in crate::rpc) enum Recovered {
    /// It had not begun.
    Untouched,
    /// It is complete now, with this result.
    Moved(Value),
    /// The thread stays where it was; the text says where its work is.
    Back(String),
}

fn stash_named(cwd: &Path, name: &str) -> Option<String> {
    let entries = git(cwd, &["stash", "list", "--format=%H %gs"]).ok()?;
    let mut entries = entries.lines().filter(|_| !name.is_empty());
    let entry = entries.find(|entry| entry.ends_with(name))?;
    entry.split_once(' ').map(|(commit, _)| commit.to_string())
}

/// Finishes the handoff of `journal` or takes it back. Files that changed since are left alone:
/// what then does not fit stays in the Git stash, and the text says so.
pub(in crate::rpc) fn recover(journal: &Journal) -> Recovered {
    const CLOSED: &str = "Saint closed while this thread was moving.";
    let cwd = Path::new(&journal.request.cwd);
    let path = Path::new(&journal.path);
    let local = Local {
        cwd,
        branch: journal.local_branch.clone(),
        head: journal.local_head.clone(),
    };
    let moved = stash_named(cwd, &journal.thread_stash);
    let kept = stash_named(cwd, &journal.local_stash);
    let is_clean = saint_git::git_status(cwd).is_ok_and(|status| status.entries.is_empty());
    let there = path.join(".git").exists() && head(path).is_some();
    let mut recovery = Recovery::default();
    let in_stash = |name: &str| {
        format!("{CLOSED} Its uncommitted changes are in the Git stash as \"{name}\". Run `git stash list` in the project to recover them.")
    };

    if !journal.request.to_local {
        if there {
            if !journal.made {
                // Git may have been stopped while it filled the folder, which holds nothing else.
                let _ = git(path, &["reset", "--hard"]);
            }
            if moved.is_none() && journal.existed && !is_clean {
                return Recovered::Untouched;
            }
            if unstash(path, moved.as_deref()).is_err() {
                return Recovered::Back(in_stash(&journal.thread_stash));
            }
            return match now_in_worktree(&journal.path, moved.is_some(), CLOSED) {
                Ok(result) => Recovered::Moved(result),
                Err(error) => Recovered::Back(format!("{CLOSED} {error}")),
            };
        }
        let on = branch(cwd).ok().flatten();
        if moved.is_none() && (on == local.branch || !is_clean) {
            return Recovered::Untouched;
        }
        if !is_clean {
            return Recovered::Back(in_stash(&journal.thread_stash));
        }
        let _ = git(cwd, &["worktree", "prune"]);
        local.restore(moved.as_deref(), &mut recovery);
        return Recovered::Back(recovery.after(CLOSED));
    }

    if there {
        if moved.is_none() && kept.is_none() {
            return Recovered::Untouched;
        }
        if moved.is_some() {
            // Brings back what a removal had deleted already, and overwrites nothing.
            let _ = git(path, &["checkout-index", "--all", "--quiet"]);
        }
        for (place, stash, done, not) in [
            (
                path,
                &moved,
                "The thread changes were restored to its worktree.",
                "The thread changes remain in the Git stash.",
            ),
            (
                cwd,
                &kept,
                "Previous local changes were restored.",
                "Previous local changes remain in the Git stash. Run `git stash list` in Local to recover them.",
            ),
        ] {
            if stash.is_some() {
                let back = recovery.note(unstash(place, stash.as_deref()), "");
                recovery.say(back, done, not);
            }
        }
        return Recovered::Back(recovery.after(CLOSED));
    }
    let on = branch(cwd).ok().flatten();
    let at_target = match &journal.target {
        Some(target) => on.as_ref() == Some(target),
        None => on.is_none() && head(cwd) == journal.head,
    };
    if moved.is_none() && at_target {
        // The thread's work had arrived; only the user's own is still to come back.
        let conflict = unstash(cwd, kept.as_deref()).is_err();
        return Recovered::Moved(now_local(journal, true, conflict, CLOSED));
    }
    if !is_clean {
        let names = [
            (&moved, &journal.thread_stash),
            (&kept, &journal.local_stash),
        ];
        let names = names.iter().filter(|(stash, _)| stash.is_some());
        let names: Vec<&str> = names.map(|(_, name)| name.as_str()).collect();
        return Recovered::Back(in_stash(&names.join("\" and \"")));
    }
    let _ = git(cwd, &["worktree", "prune"]);
    let left = Left {
        path: &journal.path,
        branch: journal.branch.clone(),
        head: journal.head.clone(),
        stash: moved,
    };
    local.restore(kept.as_deref(), &mut recovery);
    left.restore(cwd, &mut recovery);
    Recovered::Back(recovery.after(CLOSED))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::Scratch;

    struct Repo {
        root: Scratch,
    }

    impl Repo {
        fn new() -> Self {
            let root = Scratch::create("thread-handoff-test").unwrap();
            let repo = Self { root };
            std::fs::create_dir(repo.cwd()).unwrap();
            for args in [
                &["init", "-q", "-b", "main"][..],
                &["config", "user.name", "t"],
                &["config", "user.email", "t@example.invalid"],
                &["config", "core.autocrlf", "false"],
            ] {
                git(&repo.cwd(), args).unwrap();
            }
            repo.write(&repo.cwd(), "a.txt", "one\n");
            repo.commit(&repo.cwd(), "first");
            repo
        }

        fn cwd(&self) -> std::path::PathBuf {
            self.root.0.join("repo")
        }

        fn write(&self, dir: &Path, name: &str, text: &str) {
            std::fs::write(dir.join(name), text).unwrap();
        }

        fn read(&self, dir: &Path, name: &str) -> String {
            std::fs::read_to_string(dir.join(name)).unwrap_or_default()
        }

        fn commit(&self, dir: &Path, message: &str) {
            git(dir, &["add", "-A"]).unwrap();
            git(dir, &["commit", "-qm", message]).unwrap();
        }

        fn stashes(&self) -> String {
            git(&self.cwd(), &["stash", "list"]).unwrap()
        }

        fn request(&self, to_local: bool) -> Request {
            Request {
                cwd: self.cwd().to_string_lossy().into_owned(),
                to_local,
                current_branch: Some("main".into()),
                worktree_path: None,
                associated_path: None,
                associated_branch: None,
                associated_ref: None,
                preferred_local_branch: Some("main".into()),
                preferred_base: Some("main".into()),
                preferred_name: None,
            }
        }

        fn run(&self, request: &Request) -> Result<Value, String> {
            run(request, &self.root.0.join("worktrees"), &|_| Ok(()))
        }

        /// Runs the handoff and returns what it wrote down first and last.
        fn journal(&self, request: &Request) -> (Journal, Journal, Value) {
            let notes = std::cell::RefCell::new(Vec::new());
            let done = run(request, &self.root.0.join("worktrees"), &|journal| {
                let text = serde_json::to_string(journal).unwrap();
                notes
                    .borrow_mut()
                    .push(serde_json::from_str::<Journal>(&text).unwrap());
                Ok(())
            });
            let notes = notes.into_inner();
            (
                notes[0].clone(),
                notes.last().unwrap().clone(),
                done.unwrap(),
            )
        }

        /// A thread in a new worktree on `saint/work`, and the request that takes it back.
        fn in_worktree(&self) -> (std::path::PathBuf, Request) {
            let mut request = self.request(false);
            request.preferred_name = Some("saint/work".into());
            let moved = self.run(&request).unwrap();
            assert_eq!(moved["branch"], "saint/work");
            let text = |key: &str| moved[key].as_str().map(str::to_string);
            let mut back = self.request(true);
            back.current_branch = text("branch");
            back.worktree_path = text("worktreePath");
            back.associated_path = text("associatedWorktreePath");
            back.associated_branch = text("associatedWorktreeBranch");
            back.associated_ref = text("associatedWorktreeRef");
            (back.worktree_path.clone().unwrap().into(), back)
        }
    }

    #[test]
    fn uncommitted_work_moves_into_the_worktree() {
        let repo = Repo::new();
        repo.write(&repo.cwd(), "draft.txt", "draft\n");
        let (worktree, _) = repo.in_worktree();
        assert_eq!(repo.read(&worktree, "draft.txt"), "draft\n");
        assert!(!repo.cwd().join("draft.txt").exists());
        assert_eq!(repo.stashes(), "");
        assert_eq!(branch(&repo.cwd()).unwrap().as_deref(), Some("main"));
    }

    #[test]
    fn a_thread_comes_back_with_its_commits_and_leaves_local_work_alone() {
        let repo = Repo::new();
        let (worktree, back) = repo.in_worktree();
        repo.write(&worktree, "b.txt", "committed\n");
        repo.commit(&worktree, "from the thread");
        repo.write(&worktree, "c.txt", "not committed\n");
        repo.write(&repo.cwd(), "mine.txt", "mine\n");

        let moved = repo.run(&back).unwrap();
        assert_eq!(moved["branch"], "saint/work");
        assert_eq!(moved["conflictsDetected"], false);
        let cwd = repo.cwd();
        assert_eq!(branch(&cwd).unwrap().as_deref(), Some("saint/work"));
        for (name, text) in [
            ("b.txt", "committed\n"),
            ("c.txt", "not committed\n"),
            ("mine.txt", "mine\n"),
        ] {
            assert_eq!(repo.read(&cwd, name), text, "{name}");
        }
        assert!(!worktree.exists());
        assert_eq!(repo.stashes(), "");

        // And into the same worktree again.
        let mut again = repo.request(false);
        again.current_branch = back.current_branch.clone();
        again.associated_path = back.associated_path.clone();
        again.associated_branch = back.associated_branch.clone();
        let moved = repo.run(&again).unwrap();
        assert_eq!(moved["branch"], "saint/work");
        assert_eq!(branch(&cwd).unwrap().as_deref(), Some("main"));
        assert_eq!(repo.read(&worktree, "c.txt"), "not committed\n");
    }

    #[test]
    fn commits_without_a_branch_get_one_or_stay_where_they_are() {
        let repo = Repo::new();
        let (worktree, back) = repo.in_worktree();
        git(&worktree, &["checkout", "-q", "--detach"]).unwrap();
        repo.write(&worktree, "b.txt", "loose\n");
        repo.commit(&worktree, "loose");
        let commit = head(&worktree).unwrap();
        // A branch named `saint/rescued-<commit>/x` leaves no room for the one that is needed.
        let blocked = format!("saint/rescued-{}/x", &commit[..8]);
        git(&repo.cwd(), &["branch", &blocked]).unwrap();
        let error = repo.run(&back).unwrap_err();
        assert!(error.contains("commits without a branch"), "{error}");
        assert_eq!(head(&worktree).as_deref(), Some(commit.as_str()));

        git(&repo.cwd(), &["branch", "-D", &blocked]).unwrap();
        repo.run(&back).unwrap();
        assert_eq!(head(&repo.cwd()).as_deref(), Some(commit.as_str()));
        assert_eq!(repo.read(&repo.cwd(), "b.txt"), "loose\n");
    }

    #[test]
    fn local_edits_of_the_same_file_are_never_overwritten() {
        let repo = Repo::new();
        let (worktree, back) = repo.in_worktree();
        repo.write(&worktree, "a.txt", "thread\n");
        repo.write(&repo.cwd(), "a.txt", "mine\n");
        let moved = repo.run(&back).unwrap();
        // The thread's work is there and the user's own edit waits in the stash.
        assert_eq!(moved["conflictsDetected"], true, "{moved}");
        assert!(moved["message"].as_str().unwrap().contains("kept for recovery"));
        let kept = git(&repo.cwd(), &["show", "stash@{0}:a.txt"]).unwrap();
        assert_eq!(kept, "mine");
    }

    #[test]
    fn a_failed_checkout_puts_everything_back() {
        let repo = Repo::new();
        let (worktree, mut back) = repo.in_worktree();
        repo.write(&worktree, "c.txt", "thread\n");
        repo.write(&repo.cwd(), "mine.txt", "mine\n");
        // The repository's own hook refuses the first checkout in Local.
        let hook = "#!/bin/sh\n[ -f .git/refuse ] || exit 0\nrm .git/refuse\nexit 1\n";
        repo.write(&repo.cwd().join(".git"), "refuse", "");
        std::fs::create_dir_all(repo.cwd().join(".git/hooks")).unwrap();
        repo.write(&repo.cwd().join(".git/hooks"), "post-checkout", hook);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let hook = repo.cwd().join(".git/hooks/post-checkout");
            std::fs::set_permissions(hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        back.associated_ref = head(&worktree);

        let error = repo.run(&back).unwrap_err();
        assert!(error.contains("The original worktree was recreated."), "{error}");
        assert!(error.contains("Local checkout was restored."), "{error}");
        assert_eq!(branch(&repo.cwd()).unwrap().as_deref(), Some("main"));
        assert_eq!(repo.read(&worktree, "c.txt"), "thread\n");
        assert_eq!(repo.read(&repo.cwd(), "mine.txt"), "mine\n");
        assert_eq!(repo.stashes(), "");
    }

    #[test]
    fn ignored_files_are_never_deleted_with_the_worktree() {
        let repo = Repo::new();
        repo.write(
            &repo.cwd(),
            ".gitignore",
            ".env\n*.db\nnode_modules/\ndata/\n",
        );
        repo.commit(&repo.cwd(), "ignore");
        let (worktree, back) = repo.in_worktree();
        for folder in ["node_modules", "data"] {
            std::fs::create_dir(worktree.join(folder)).unwrap();
            repo.write(&worktree.join(folder), "file", "text");
        }
        repo.write(&worktree, "rows.db", "rows");
        for dir in [&worktree, &repo.cwd()] {
            repo.write(dir, ".env", "KEY=1\n");
        }
        repo.write(&worktree, "c.txt", "draft\n");
        let error = repo.run(&back).unwrap_err();
        assert!(
            error.contains("data/, rows.db.") && !error.contains(".env"),
            "{error}"
        );
        assert_eq!(repo.read(&worktree, "rows.db"), "rows");
        assert_eq!(repo.read(&worktree, "c.txt"), "draft\n");
        std::fs::remove_file(worktree.join("rows.db")).unwrap();
        std::fs::remove_dir_all(worktree.join("data")).unwrap();
        repo.run(&back).unwrap();
        assert_eq!(repo.read(&repo.cwd(), "c.txt"), "draft\n");
    }

    /// Repeats the steps of `to_local` one by one and lets the server die after each.
    #[test]
    fn a_handoff_to_local_that_was_cut_off_is_made_good() {
        for steps in 0..=5 {
            let repo = Repo::new();
            let (worktree, back) = repo.in_worktree();
            let cwd = repo.cwd();
            // What a whole handoff writes down, taken from one that finds nothing to move.
            let (journal, ..) = repo.journal(&back);
            git(&cwd, &["checkout", "-q", "main"]).unwrap();
            git(
                &cwd,
                &["worktree", "add", "-q", &journal.path, "saint/work"],
            )
            .unwrap();
            repo.write(&worktree, "c.txt", "thread\n");
            repo.write(&cwd, "mine.txt", "mine\n");
            let step = |number: usize, run: &dyn Fn()| {
                if number <= steps {
                    run();
                }
            };
            step(1, &|| drop(stash(&cwd, &journal.local_stash).unwrap()));
            step(2, &|| {
                drop(stash(&worktree, &journal.thread_stash).unwrap())
            });
            step(3, &|| {
                managed_worktrees::remove_worktree(&cwd, &journal.path, false, false).unwrap()
            });
            step(4, &|| {
                drop(git(&cwd, &["checkout", "-q", "saint/work"]).unwrap())
            });
            step(5, &|| {
                let stash = stash_named(&cwd, &journal.thread_stash);
                unstash(&cwd, stash.as_deref()).unwrap();
            });
            let recovered = recover(&journal);
            let moved = match recovered {
                Recovered::Moved(result) => {
                    assert_eq!(result["branch"], "saint/work");
                    true
                }
                Recovered::Back(_) => false,
                Recovered::Untouched => {
                    assert_eq!(steps, 0);
                    false
                }
            };
            assert_eq!(moved, steps == 5, "{steps}");
            let work = if moved { &cwd } else { &worktree };
            assert_eq!(repo.read(work, "c.txt"), "thread\n", "{steps}");
            assert_eq!(repo.read(&cwd, "mine.txt"), "mine\n", "{steps}");
            let on = branch(&cwd).unwrap();
            assert_eq!(
                on.as_deref(),
                Some(if moved { "saint/work" } else { "main" })
            );
            assert_eq!(repo.stashes(), "", "{steps}");
        }
    }

    #[test]
    fn a_handoff_into_a_worktree_that_was_cut_off_is_made_good() {
        for steps in 0..=3 {
            let repo = Repo::new();
            let cwd = repo.cwd();
            let mut request = repo.request(false);
            request.preferred_name = Some("saint/work".into());
            let (first, last, _) = repo.journal(&request);
            git(&cwd, &["worktree", "remove", &first.path]).unwrap();
            git(&cwd, &["branch", "-qD", "saint/work"]).unwrap();
            repo.write(&cwd, "draft.txt", "draft\n");
            if steps >= 1 {
                stash(&cwd, &first.thread_stash).unwrap();
            }
            if steps >= 2 {
                worktree(&request, &first.path, Some("main")).unwrap();
            }
            if steps >= 3 {
                let stash = stash_named(&cwd, &first.thread_stash);
                unstash(Path::new(&first.path), stash.as_deref()).unwrap();
            }
            let moved = match recover(if steps >= 3 { &last } else { &first }) {
                Recovered::Moved(result) => result["branch"] == "saint/work",
                _ => false,
            };
            assert_eq!(moved, steps >= 2, "{steps}");
            let work = if moved { Path::new(&first.path) } else { &cwd };
            assert_eq!(repo.read(work, "draft.txt"), "draft\n", "{steps}");
            assert_eq!(repo.stashes(), "", "{steps}");
        }
    }

    /// Edits made after the server died are the user's: the stash waits instead.
    #[test]
    fn recovery_leaves_newer_edits_alone_and_says_where_the_work_is() {
        let repo = Repo::new();
        let (worktree, back) = repo.in_worktree();
        let (journal, ..) = repo.journal(&back);
        let cwd = repo.cwd();
        repo.write(&cwd, "c.txt", "thread\n");
        stash(&cwd, &journal.thread_stash).unwrap();
        repo.write(&cwd, "a.txt", "newer\n");
        let Recovered::Back(text) = recover(&journal) else {
            panic!("the work did not arrive")
        };
        assert!(text.contains(&journal.thread_stash), "{text}");
        assert_eq!(repo.read(&cwd, "a.txt"), "newer\n");
        assert!(repo.stashes().contains(&journal.thread_stash) && !worktree.exists());
    }

    #[test]
    fn a_worktree_needs_a_target() {
        let repo = Repo::new();
        repo.write(&repo.cwd(), "draft.txt", "draft\n");
        let error = repo.run(&repo.request(false)).unwrap_err();
        assert!(error.contains("no worktree target"), "{error}");
        let mut taken = repo.request(false);
        taken.preferred_name = Some("main".into());
        assert!(repo.run(&taken).unwrap_err().contains("Local checkout was restored."));
        assert_eq!(repo.read(&repo.cwd(), "draft.txt"), "draft\n");
        assert_eq!(repo.stashes(), "");
    }
}
