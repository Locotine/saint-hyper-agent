//! Switching branches and pulling (TypeScript `GitCore.checkoutBranch`, `stashAndCheckout` and
//! `pullCurrentBranch`). The app offers "Stash & Switch" and stash recovery by the wording of
//! these errors (`BranchToolbarBranchSelector.tsx`), so the wording is part of the contract.

use std::path::Path;

use saint_git::GitError;

use crate::rpc_ws::RpcError;

fn git(cwd: &Path, args: &[&str]) -> Result<String, GitError> {
    saint_git::run_git_with_env(cwd, args, None)
}

fn reason(error: GitError) -> String {
    match error {
        GitError::CommandFailed { stderr, .. } => stderr.trim().to_string(),
        other => other.to_string(),
    }
}

/// The files, as a list, that keep Git from changing the working tree.
fn blocking_files(stderr: &str) -> Option<String> {
    let listed = [
        "Your local changes to the following files would be overwritten by ",
        "The following untracked working tree files would be overwritten by ",
    ]
    .into_iter()
    .find_map(|start| stderr.split_once(start)?.1.split_once(':'))?
    .1;
    // Git indents the files with a tab. The advice after them is not always there.
    let files: Vec<String> = listed
        .lines()
        .skip(1)
        .map_while(|line| line.strip_prefix('\t'))
        .map(|file| format!("  - {}", file.trim_end()))
        .collect();
    (!files.is_empty()).then(|| files.join("\n"))
}

/// A remote branch opens the local branch that follows it, new when there is none; checking the
/// remote name out as it is would leave a detached HEAD.
fn checkout_args(cwd: &Path, branch: &str) -> Vec<String> {
    let exists = |name: String| git(cwd, &["show-ref", "--verify", "--quiet", &name]).is_ok();
    let as_named = vec!["checkout".to_string(), branch.to_string()];
    if exists(format!("refs/heads/{branch}")) || !exists(format!("refs/remotes/{branch}")) {
        return as_named;
    }
    let format = "--format=%(refname:short)%09%(upstream:short)";
    let locals = git(cwd, &["for-each-ref", format, "refs/heads"]).unwrap_or_default();
    let follows = locals
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .find(|(_, upstream)| upstream.trim() == branch);
    if let Some((local, _)) = follows {
        return vec!["checkout".into(), local.into()];
    }
    match branch.split_once('/') {
        // The name is taken by a branch that follows something else.
        Some((_, local)) if exists(format!("refs/heads/{local}")) => as_named,
        _ => vec!["checkout".into(), "--track".into(), branch.into()],
    }
}

pub(crate) fn checkout(cwd: &Path, branch: &str) -> Result<(), RpcError> {
    if branch.starts_with('-') {
        return Err(RpcError::new("Invalid branch name."));
    }
    let args = checkout_args(cwd, branch);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    git(cwd, &args).map(drop).map_err(|error| {
        let reason = reason(error);
        let message = match blocking_files(&reason) {
            Some(files) => format!("Uncommitted changes block checkout to {branch}:\n{files}"),
            None => format!(
                "Git command failed in GitCore.checkoutBranch.checkout: git {} ({}) - {reason}",
                args.join(" "),
                cwd.display(),
            ),
        };
        RpcError::exception("Error", message)
    })
}

/// Takes the uncommitted work along to `branch`. Work that does not fit there stays in the stash.
pub(crate) fn stash_and_checkout(cwd: &Path, branch: &str) -> Result<(), RpcError> {
    let failed = |error: GitError| RpcError::new(error.to_string());
    let message = format!(
        "saint: stash before switching to {branch} ({})",
        uuid::Uuid::new_v4()
    );
    saint_git::git_stash_push(cwd, Some(&message)).map_err(failed)?;
    let stashes = || git(cwd, &["stash", "list", "--format=%H %gs"]);
    let list = stashes().map_err(failed)?;
    // Never touch a stash that was there before.
    let created = list
        .lines()
        .find(|line| line.ends_with(&message))
        .and_then(|line| line.split_once(' '))
        .map(|(hash, _)| hash.to_string());
    let switched = checkout(cwd, branch);
    let Some(hash) = created else {
        return switched;
    };
    if let Err(error) = git(cwd, &["stash", "apply", &hash]) {
        tracing::warn!(%error, hash, "Could not apply the stash after switching branches");
        if switched.is_ok() {
            // The new branch was clean before the stash was applied; the work is in the stash.
            // Remove ONLY the untracked files the stash itself carried (its `^3` tree), never a
            // blanket `clean -fd`: that permanently deleted pre-existing untracked or ignored
            // files (e.g. a `.env` ignored on the source branch but not on the target) that were
            // never in the stash, while the message still claimed the work was saved.
            if let Ok(untracked) =
                git(cwd, &["ls-tree", "-r", "-z", "--name-only", &format!("{hash}^3")])
            {
                for rel in untracked.split('\0').filter(|path| !path.is_empty()) {
                    let _ = std::fs::remove_file(cwd.join(rel));
                }
            }
            // Last, because the new branch may track a file of the same name: this brings it back.
            if let Err(error) = git(cwd, &["reset", "--hard"]) {
                tracing::warn!(%error, "Could not undo a partly applied stash");
            }
        }
        return Err(RpcError::exception(
            "Error",
            "Stash could not be applied. Your changes are still saved in the stash.",
        ));
    }
    let position = stashes().ok().and_then(|list| {
        let found = list.lines().position(|line| line.starts_with(&hash))?;
        Some(format!("stash@{{{found}}}"))
    });
    if let Some(position) = position {
        if let Err(error) = saint_git::git_stash_drop(cwd, Some(&position)) {
            tracing::warn!(%error, "Could not drop a stash that was applied");
        }
    }
    switched
}

/// Why a pull failed, in words that say what to do about local changes.
pub(crate) fn pull_error(error: GitError) -> String {
    let message = error.to_string();
    match blocking_files(&message) {
        Some(files) => {
            format!("Local changes block pull. Commit or stash these files first:\n{files}")
        }
        None => message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::Scratch;

    /// A clone whose `origin` also has the branch `other`, where `a.txt` differs.
    fn clone() -> (Scratch, std::path::PathBuf) {
        let root = Scratch::create("checkout-test").unwrap();
        let origin = root.0.join("origin");
        std::fs::create_dir(&origin).unwrap();
        let run = |cwd: &Path, args: &[&str]| git(cwd, args).unwrap();
        run(&origin, &["init", "-q", "-b", "main"]);
        std::fs::write(origin.join("a.txt"), "one\n").unwrap();
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let commit = |message: &str| {
            run(&origin, &["add", "-A"]);
            run(&origin, &[&identity[..], &["commit", "-qm", message]].concat());
        };
        commit("first");
        run(&origin, &["checkout", "-qb", "other"]);
        std::fs::write(origin.join("a.txt"), "other\n").unwrap();
        commit("second");
        run(&origin, &["checkout", "-q", "main"]);
        run(&root.0, &["clone", "-q", "origin", "local"]);
        let local = root.0.join("local");
        run(&local, &["config", "user.name", "t"]);
        run(&local, &["config", "user.email", "t@example.invalid"]);
        (root, local)
    }

    fn head(cwd: &Path) -> String {
        git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap().trim().to_string()
    }

    #[test]
    fn a_remote_branch_opens_its_local_branch() {
        let (_root, local) = clone();
        checkout(&local, "origin/other").unwrap();
        assert_eq!(head(&local), "other");
        checkout(&local, "main").unwrap();
        checkout(&local, "origin/other").unwrap();
        assert_eq!(head(&local), "other");
        assert!(checkout(&local, "-f").is_err());
    }

    #[test]
    fn changed_files_that_block_a_checkout_are_listed() {
        let (_root, local) = clone();
        checkout(&local, "origin/other").unwrap();
        std::fs::write(local.join("a.txt"), "mine\n").unwrap();
        let error = checkout(&local, "main").unwrap_err();
        assert_eq!(
            error.message,
            "Uncommitted changes block checkout to main:\n  - a.txt"
        );
    }

    #[test]
    fn blocking_files_are_found_with_and_without_advice() {
        let start = "error: Your local changes to the following files would be overwritten by \
                     checkout:\n\ta.txt\n\tsub dir/b.txt\n";
        let advice = "Please commit your changes or stash them before you switch branches.\n";
        for end in [advice, "\n", ""] {
            assert_eq!(
                blocking_files(&format!("{start}{end}Aborting")).unwrap(),
                "  - a.txt\n  - sub dir/b.txt"
            );
        }
        let untracked = "error: The following untracked working tree files would be overwritten \
                         by checkout:\n\tnew.txt\n\nAborting";
        assert_eq!(blocking_files(untracked).unwrap(), "  - new.txt");
        assert_eq!(blocking_files("error: pathspec 'x' did not match"), None);
    }

    #[test]
    fn work_that_does_not_fit_stays_in_the_stash() {
        let (_root, local) = clone();
        std::fs::write(local.join("new.txt"), "new\n").unwrap();
        stash_and_checkout(&local, "origin/other").unwrap();
        assert_eq!(head(&local), "other");
        assert!(local.join("new.txt").exists());
        assert_eq!(git(&local, &["stash", "list"]).unwrap(), "");

        std::fs::write(local.join("a.txt"), "mine\n").unwrap();
        let error = stash_and_checkout(&local, "main").unwrap_err();
        assert!(error.message.starts_with("Stash could not be applied"), "{}", error.message);
        assert_eq!(head(&local), "main");
        assert_eq!(git(&local, &["status", "--porcelain"]).unwrap(), "");
        let kept = git(&local, &["show", "stash@{0}:a.txt"]).unwrap();
        assert_eq!(kept.trim(), "mine");
    }

    #[test]
    fn a_conflicted_stash_switch_keeps_an_ignored_file_it_never_stashed() {
        let (_root, local) = clone();
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        // On `other`, ignore `.env`; `main` does not. `stash push -u` skips ignored files, so
        // `.env` is never in the stash and must not be deleted when the stash apply conflicts.
        checkout(&local, "origin/other").unwrap();
        std::fs::write(local.join(".gitignore"), ".env\n").unwrap();
        git(&local, &["add", ".gitignore"]).unwrap();
        git(&local, &[&identity[..], &["commit", "-qm", "ignore env"]].concat()).unwrap();
        std::fs::write(local.join(".env"), "SECRET=keep\n").unwrap();
        std::fs::write(local.join("a.txt"), "mine\n").unwrap();
        let error = stash_and_checkout(&local, "main").unwrap_err();
        assert!(error.message.starts_with("Stash could not be applied"), "{}", error.message);
        assert_eq!(head(&local), "main");
        assert!(local.join(".env").exists(), ".env was deleted by the stash undo");
        assert_eq!(std::fs::read_to_string(local.join(".env")).unwrap(), "SECRET=keep\n");
    }

    #[test]
    fn a_stashed_file_that_the_new_branch_tracks_is_not_deleted_there() {
        let (_root, local) = clone();
        checkout(&local, "origin/other").unwrap();
        std::fs::write(local.join("new.txt"), "tracked\n").unwrap();
        git(&local, &["add", "new.txt"]).unwrap();
        git(&local, &["commit", "-qm", "track it"]).unwrap();
        checkout(&local, "main").unwrap();
        std::fs::write(local.join("new.txt"), "mine\n").unwrap();
        let error = stash_and_checkout(&local, "other").unwrap_err();
        assert!(
            error.message.starts_with("Stash could not be applied"),
            "{}",
            error.message
        );
        assert_eq!(git(&local, &["status", "--porcelain"]).unwrap(), "");
        assert_eq!(
            std::fs::read_to_string(local.join("new.txt"))
                .unwrap()
                .trim(),
            "tracked"
        );
        assert_eq!(
            git(&local, &["show", "stash@{0}^3:new.txt"])
                .unwrap()
                .trim(),
            "mine"
        );
    }

    #[test]
    fn a_failed_switch_gives_the_work_back() {
        let (_root, local) = clone();
        std::fs::write(local.join("new.txt"), "new\n").unwrap();
        assert!(stash_and_checkout(&local, "no-such-branch").is_err());
        assert_eq!(head(&local), "main");
        assert!(local.join("new.txt").exists());
        assert_eq!(git(&local, &["stash", "list"]).unwrap(), "");
    }
}
