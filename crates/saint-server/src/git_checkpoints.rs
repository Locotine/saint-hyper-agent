//! Hidden git refs that remember a checkout before and after each turn (TypeScript
//! `CheckpointStore.ts`): `refs/saint/checkpoints/<base64url thread>/turn/<n>` after turn n,
//! `turn/0` before the first one, and `turn-start/<base64url turn>` before each turn.
//!
//! Everything here blocks on git; callers use `spawn_blocking`.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde_json::{json, Value};
use uuid::Uuid;

const PREFIX: &str = "refs/saint/checkpoints";

fn family(thread_id: &str) -> String {
    format!("{PREFIX}/{}", URL_SAFE_NO_PAD.encode(thread_id))
}

/// Unpadded base64url keeps refs valid names, and shared with the TypeScript server.
pub(crate) fn turn_ref(thread_id: &str, turn_count: i64) -> String {
    format!("{}/turn/{turn_count}", family(thread_id))
}

pub(crate) fn turn_start_ref(thread_id: &str, turn_id: &str) -> String {
    let turn = URL_SAFE_NO_PAD.encode(turn_id);
    format!("{}/turn-start/{turn}", family(thread_id))
}

/// Where a revert keeps the files it is about to replace.
pub(crate) fn rescue_ref(thread_id: &str) -> String {
    let token = Uuid::new_v4().simple();
    format!("{}/revert-rescue/{token}", family(thread_id))
}

/// Whether `name` is a checkpoint after a turn of this thread, not a mark such as `turn-3` that
/// a turn outside a repository leaves.
pub(crate) fn is_turn_ref(name: &str, thread_id: &str) -> bool {
    name.starts_with(&format!("{}/turn/", family(thread_id)))
}

/// Layout used before [`turn_ref`]; read only, never written.
fn legacy_turn_ref(thread_id: &str, turn_count: i64) -> String {
    let kept = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let segment: String = thread_id
        .chars()
        .map(|c| if kept(c) { c } else { '_' })
        .collect();
    format!("{PREFIX}/{segment}/{turn_count}")
}

struct Git<'a> {
    cwd: &'a Path,
    /// An index of our own, so the user's stays as it is.
    index: Option<&'a Path>,
}

impl Git<'_> {
    fn output(&self, args: &[&str]) -> Result<Output, String> {
        let mut cmd = Command::new("git");
        cmd.current_dir(self.cwd)
            .args(["-c", "core.quotePath=false"])
            .args(args)
            .stdin(Stdio::null());
        if let Some(index) = self.index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        cmd.output()
            .map_err(|error| format!("Could not run git {}: {error}", args[0]))
    }

    fn run(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let output = self.output(args)?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if detail.is_empty() {
            format!("git {} failed", args[0])
        } else {
            detail
        })
    }

    fn text(&self, args: &[&str]) -> Result<String, String> {
        Ok(String::from_utf8_lossy(&self.run(args)?).trim().to_string())
    }

    fn commit(&self, name: &str) -> Option<String> {
        let name = format!("{name}^{{commit}}");
        let commit = self.text(&["rev-parse", "--verify", "--quiet", &name]);
        commit.ok().filter(|commit| !commit.is_empty())
    }

    fn paths(&self, args: &[&str]) -> Result<Vec<String>, String> {
        let listed = self.run(args)?;
        let paths = listed
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty());
        Ok(paths
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect())
    }
}

fn git(cwd: &Path) -> Git<'_> {
    Git { cwd, index: None }
}

/// A folder of our own that is gone when this is dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("saint-checkpoint-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).map_err(|error| error.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let private = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(&dir, private).map_err(|error| error.to_string())?;
        }
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn is_repository(cwd: &Path) -> bool {
    let inside = git(cwd).text(&["rev-parse", "--is-inside-work-tree"]);
    cwd.is_dir() && inside.is_ok_and(|inside| inside == "true")
}

/// The top folder of the checkout `cwd` is in.
pub(crate) fn checkout_root(cwd: &Path) -> PathBuf {
    let root = git(cwd).text(&["rev-parse", "--show-toplevel"]);
    let root = root.map_or_else(|_| cwd.to_path_buf(), PathBuf::from);
    std::fs::canonicalize(&root).unwrap_or(root)
}

pub(crate) fn exists(cwd: &Path, name: &str) -> bool {
    git(cwd).commit(name).is_some()
}

/// Fills `index` with the files as they are now.
fn index_worktree(cwd: &Path, index: &Path) -> Result<(), String> {
    let private = Git {
        cwd,
        index: Some(index),
    };
    let current = git(cwd).text(&["rev-parse", "--git-path", "index"])?;
    let current = cwd.join(current);
    // Starting from the user's index keeps what git knows about unchanged files, so it does not
    // have to read all of them again.
    let times = std::fs::metadata(&current).and_then(|meta| meta.modified());
    if let Ok(modified) = times {
        std::fs::copy(&current, index).map_err(|error| error.to_string())?;
        // Exits with an error when a file changed; `add` below takes care of those.
        private.output(&["update-index", "-q", "--really-refresh"])?;
        // An index newer than a file makes git trust that file's times. Keep the real age, or a
        // quick rewrite of the same size would be missed.
        let file = std::fs::File::options().write(true).open(index);
        file.and_then(|file| file.set_modified(modified))
            .map_err(|error| error.to_string())?;
    } else if exists(cwd, "HEAD") {
        private.run(&["read-tree", "HEAD"])?;
    }
    private.run(&["add", "-A", "--", "."])?;
    Ok(())
}

/// Points `name` at the files as they are now. Once `cancelled` is set, nothing is recorded.
pub(crate) fn capture(cwd: &Path, name: &str, cancelled: &AtomicBool) -> Result<(), String> {
    let scratch = Scratch::new()?;
    let index = scratch.0.join("index");
    index_worktree(cwd, &index)?;
    let private = Git {
        cwd,
        index: Some(&index),
    };
    let tree = private.text(&["write-tree"])?;
    let message = format!("Saint checkpoint ref={name}");
    let commit = git(cwd).text(&[
        "-c",
        "user.name=Saint",
        "-c",
        "user.email=saint@users.noreply.github.com",
        "commit-tree",
        &tree,
        "-m",
        &message,
    ])?;
    if !cancelled.load(Ordering::Relaxed) {
        git(cwd).run(&["update-ref", name, &commit])?;
    }
    Ok(())
}

/// Remembers the files before turn `turn_count`.
pub(crate) fn capture_turn_start(
    cwd: &Path,
    thread_id: &str,
    turn_id: &str,
    turn_count: i64,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let start = turn_start_ref(thread_id, turn_id);
    capture(cwd, &start, cancelled)?;
    let first = turn_ref(thread_id, 0);
    if turn_count == 1 && !cancelled.load(Ordering::Relaxed) && !exists(cwd, &first) {
        copy(cwd, &start, &first)?;
    }
    Ok(())
}

/// Remembers the files after turn `turn_count` and says what the turn changed. `None` outside a
/// repository.
pub(crate) fn capture_turn_end(
    cwd: &Path,
    thread_id: &str,
    turn_id: &str,
    turn_count: i64,
) -> Option<(String, Vec<Value>)> {
    if !is_repository(cwd) {
        return None;
    }
    let name = turn_ref(thread_id, turn_count);
    if let Err(error) = capture(cwd, &name, &AtomicBool::new(false)) {
        tracing::warn!(%error, "Could not record a checkpoint");
        return None;
    }
    // Turns from before turn starts were recorded compare with the turn before them.
    let from = [
        turn_start_ref(thread_id, turn_id),
        turn_ref(thread_id, turn_count - 1),
        legacy_turn_ref(thread_id, turn_count - 1),
        "HEAD".to_string(),
    ];
    let from = from.iter().find(|name| exists(cwd, name))?;
    let files = changed_files(cwd, from, &name).unwrap_or_default();
    Some((name, files))
}

fn changed_files(cwd: &Path, from: &str, to: &str) -> Result<Vec<Value>, String> {
    let lines = git(cwd).paths(&[
        "diff",
        "--relative",
        "--numstat",
        "--no-renames",
        "-z",
        from,
        to,
    ])?;
    let files = lines.iter().filter_map(|line| {
        let mut columns = line.splitn(3, '\t');
        // `-` stands for a binary file.
        let mut count = || Some(columns.next()?.parse::<i64>().unwrap_or(0));
        let (additions, deletions) = (count()?, count()?);
        Some(json!({
            "path": columns.next()?,
            "kind": "modified",
            "additions": additions,
            "deletions": deletions,
        }))
    });
    Ok(files.collect())
}

/// The patch between two checkpoints; `None` when one of them is gone.
/// No screen shows a longer diff, and one reply holds up all others on its connection.
const MAX_DIFF_BYTES: usize = 20_000_000;

pub(crate) fn diff(
    cwd: &Path,
    from: &str,
    to: &str,
    ignore_whitespace: bool,
) -> Result<String, String> {
    diff_up_to(cwd, from, to, ignore_whitespace, MAX_DIFF_BYTES)
}

fn diff_up_to(
    cwd: &Path,
    from: &str,
    to: &str,
    ignore_whitespace: bool,
    limit: usize,
) -> Result<String, String> {
    let git = git(cwd);
    let unavailable = || "Checkpoint ref is unavailable for diff operation.".to_string();
    let from = git.commit(from).ok_or_else(unavailable)?;
    let to = git.commit(to).ok_or_else(unavailable)?;
    let mut args = vec![
        "-c",
        "core.quotePath=false",
        "diff",
        "--relative",
        "--patch",
        "--minimal",
        "--no-color",
        "--no-ext-diff",
    ];
    args.extend(["--no-textconv", "--src-prefix=a/", "--dst-prefix=b/"]);
    if ignore_whitespace {
        args.push("--ignore-all-space");
    }
    args.extend([from.as_str(), to.as_str()]);
    let diff = saint_git::git_diff_output(cwd, &args, limit).map_err(|error| {
        tracing::warn!(%error, "Could not read a checkpoint diff");
        unavailable()
    })?;
    if diff.truncated {
        return Err(format!(
            "These changes are too large to show (over {} MB).",
            limit / 1_000_000
        ));
    }
    Ok(diff.patch)
}

pub(crate) fn copy(cwd: &Path, from: &str, to: &str) -> Result<(), String> {
    let commit = git(cwd)
        .commit(from)
        .ok_or_else(|| format!("Checkpoint {from} is unavailable."))?;
    git(cwd).run(&["update-ref", to, &commit]).map(drop)
}

pub(crate) fn delete(cwd: &Path, names: &[String]) {
    for name in names {
        if let Err(error) = git(cwd).run(&["update-ref", "-d", name]) {
            tracing::warn!(%error, name, "Could not delete a checkpoint");
        }
    }
}

/// Makes the checkout look as it did at `name`, files that did not exist then included. What git
/// ignores stays.
fn restore(cwd: &Path, name: &str) -> Result<(), String> {
    let git = git(cwd);
    let commit = git
        .commit(name)
        .ok_or_else(|| "the checkpoint was no longer available".to_string())?;
    let source = format!("--source={commit}");
    git.run(&["restore", &source, "--worktree", "--staged", "--", "."])?;
    git.run(&["clean", "-fdq", "--", "."])?;
    if exists(cwd, "HEAD") {
        git.run(&["reset", "--quiet", "--", "."])?;
    }
    Ok(())
}

/// Restores `name`. The files that were there are put back when that fails half-way, and are
/// kept at `rescue` until the caller deletes it.
pub(crate) fn restore_with_rescue(cwd: &Path, name: &str, rescue: &str) -> Result<(), String> {
    capture(cwd, rescue, &AtomicBool::new(false)).map_err(|error| {
        format!(
            "The pre-revert workspace snapshot could not be captured, so the revert was \
             refused: {error}"
        )
    })?;
    let Err(error) = restore(cwd, name) else {
        return Ok(());
    };
    Err(match restore(cwd, rescue) {
        Ok(()) => {
            delete(cwd, &[rescue.to_string()]);
            format!("Filesystem restore failed and the workspace was put back: {error}")
        }
        Err(again) => format!(
            "Filesystem restore failed and the workspace could not be put back ({again}). The \
             pre-revert snapshot is kept at {rescue}. Restore error: {error}"
        ),
    })
}

/// Takes back only what changed between two checkpoints and keeps later edits. Fails without
/// touching a file when they are in the way.
pub(crate) fn undo_changes(cwd: &Path, from: &str, to: &str) -> Result<(), String> {
    // Patches name files from the top of the checkout.
    let root = checkout_root(cwd);
    let git = git(&root);
    let (Some(from), Some(to)) = (git.commit(from), git.commit(to)) else {
        return Err("Filesystem checkpoints are unavailable.".to_string());
    };
    let mut args = vec!["diff", "--patch", "--binary", "--full-index", "--no-color"];
    args.extend([
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ]);
    args.extend([from.as_str(), to.as_str()]);
    let patch = git.run(&args)?;
    if patch.is_empty() {
        return Ok(());
    }
    let paths = git.paths(&["diff", "--name-only", "--no-renames", "-z", &from, &to])?;
    let scratch = Scratch::new()?;
    let file = scratch.0.join("turn.patch");
    std::fs::write(&file, patch).map_err(|error| error.to_string())?;
    let file = file.to_string_lossy();
    let plain = git.output(&["apply", "--reverse", "--whitespace=nowarn", "--", &file])?;
    if !plain.status.success() {
        merge_reverse(&root, &scratch.0.join("index"), &file, &paths, &plain)?;
    }
    // Only these files' staged state follows; the rest of the user's index is left alone.
    let mut reset = vec!["reset", "--quiet", from.as_str(), "--"];
    reset.extend(paths.iter().map(String::as_str));
    if let Err(error) = git.run(&reset) {
        git.run(&["apply", "--whitespace=nowarn", "--", &file])?;
        return Err(error);
    }
    Ok(())
}

/// `git apply` refuses when a line near the change was edited since; a merge may still work.
fn merge_reverse(
    root: &Path,
    index: &Path,
    patch: &str,
    paths: &[String],
    plain: &Output,
) -> Result<(), String> {
    index_worktree(root, index)?;
    let private = Git {
        cwd: root,
        index: Some(index),
    };
    let before = private.text(&["write-tree"])?;
    let args = [
        "apply",
        "--reverse",
        "--3way",
        "--whitespace=nowarn",
        "--",
        patch,
    ];
    let merged = private.output(&args)?;
    if merged.status.success() {
        return Ok(());
    }
    // A failed merge leaves conflict marks in the files.
    let mut list = vec!["ls-tree", "-r", "--name-only", "-z", before.as_str(), "--"];
    list.extend(paths.iter().map(String::as_str));
    let known = git(root).paths(&list)?;
    if !known.is_empty() {
        let source = format!("--source={before}");
        let mut args = vec!["restore", source.as_str(), "--worktree", "--"];
        args.extend(known.iter().map(String::as_str));
        git(root).run(&args)?;
    }
    let known: HashSet<&String> = known.iter().collect();
    for path in paths.iter().filter(|path| !known.contains(path)) {
        let _ = std::fs::remove_file(root.join(path));
    }
    let said = |output: &Output| String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(format!(
        "Undo could not be applied because the workspace changed since this checkpoint. {} {}",
        said(plain),
        said(&merged)
    )
    .trim()
    .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_diff_over_the_limit_is_refused_instead_of_sent() {
        let repo = Repo::new();
        repo.write("big.txt", &"line\n".repeat(1_000));
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "big"]);
        let diff = |limit| diff_up_to(repo.dir(), "HEAD~1", "HEAD", true, limit);
        assert!(diff(1_000_000).unwrap().contains("+line"));
        assert!(diff(1_000).unwrap_err().contains("too large to show"));
        let gone = diff_up_to(repo.dir(), "nope", "HEAD", true, 1_000);
        assert!(gone.unwrap_err().contains("unavailable"));
    }

    struct Repo(Scratch);

    impl Repo {
        fn new() -> Self {
            let repo = Self(Scratch::new().unwrap());
            repo.git(&["init", "-q"]);
            // Git for Windows would write these files back with its own line endings.
            repo.git(&["config", "core.autocrlf", "false"]);
            repo.write("a.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n");
            repo.git(&["add", "."]);
            repo.git(&["commit", "-qm", "base"]);
            repo
        }

        fn dir(&self) -> &Path {
            &self.0 .0
        }

        fn git(&self, args: &[&str]) -> String {
            let mut all = vec!["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
            all.extend(args);
            git(self.dir()).text(&all).unwrap()
        }

        fn write(&self, name: &str, text: &str) {
            let path = self.dir().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn read(&self, name: &str) -> Option<String> {
            std::fs::read_to_string(self.dir().join(name)).ok()
        }

        fn turn(&self, count: i64, edit: impl Fn(&Self)) -> Vec<Value> {
            let (dir, id) = (self.dir(), format!("turn-{count}"));
            capture_turn_start(dir, "t", &id, count, &AtomicBool::new(false)).unwrap();
            edit(self);
            capture_turn_end(dir, "t", &id, count).unwrap().1
        }

        fn undo(&self, count: i64) -> Result<(), String> {
            let start = turn_start_ref("t", &format!("turn-{count}"));
            undo_changes(self.dir(), &start, &turn_ref("t", count))
        }
    }

    #[test]
    fn refs_match_the_typescript_layout() {
        // Taken from a TypeScript turn-diff payload for the same thread.
        assert_eq!(
            turn_ref("flow-b3e3a39d49d2eb4b150ea23099feca50", 1),
            "refs/saint/checkpoints/Zmxvdy1iM2UzYTM5ZDQ5ZDJlYjRiMTUwZWEyMzA5OWZlY2E1MA/turn/1"
        );
        assert_eq!(
            turn_ref("a/b c", 12),
            "refs/saint/checkpoints/YS9iIGM/turn/12"
        );
        assert_eq!(
            legacy_turn_ref("a/b c", 12),
            "refs/saint/checkpoints/a_b_c/12"
        );
        assert!(is_turn_ref(&turn_ref("a", 1), "a"));
        assert!(!is_turn_ref(&turn_ref("a", 1), "b") && !is_turn_ref("turn-1", "a"));
    }

    #[test]
    fn a_turn_after_the_layout_change_compares_with_the_legacy_ref() {
        let repo = Repo::new();
        repo.git(&["update-ref", &legacy_turn_ref("t", 1), "HEAD"]);
        repo.write("a.txt", "one\n");
        let (name, files) = capture_turn_end(repo.dir(), "t", "x", 2).unwrap();
        assert_eq!(name, turn_ref("t", 2));
        assert_eq!(files.len(), 1, "{files:?}");
    }

    #[test]
    fn a_turn_lists_only_its_own_changes() {
        let repo = Repo::new();
        repo.write("mine.txt", "written before the turn\n");
        repo.git(&["add", "mine.txt"]);
        let status = repo.git(&["status", "--porcelain"]);
        let files = repo.turn(1, |repo| {
            repo.write("ngoài lề.txt", "new\n");
            repo.write("a.txt", "9\n2\n3\n4\n5\n6\n7\n8\n9\n");
        });
        let paths: Vec<&str> = files.iter().filter_map(|f| f["path"].as_str()).collect();
        assert_eq!(paths, ["a.txt", "ngoài lề.txt"]);
        assert_eq!(
            (&files[0]["additions"], &files[0]["deletions"]),
            (&json!(1), &json!(1))
        );
        // The user's own index did not move.
        assert!(repo.git(&["status", "--porcelain"]).contains(&status));
        assert!(exists(repo.dir(), &turn_ref("t", 0)));

        let cancelled = AtomicBool::new(true);
        capture_turn_start(repo.dir(), "t", "late", 2, &cancelled).unwrap();
        assert!(!exists(repo.dir(), &turn_start_ref("t", "late")));
    }

    #[test]
    fn a_project_in_a_subfolder_sees_its_paths_and_can_undo() {
        let repo = Repo::new();
        repo.write("app/b.txt", "one\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "app"]);
        let app = repo.dir().join("app");
        let live = AtomicBool::new(false);
        capture_turn_start(&app, "t", "turn-1", 1, &live).unwrap();
        repo.write("app/b.txt", "two\n");
        repo.write("a.txt", "someone else's\n");
        let (end, files) = capture_turn_end(&app, "t", "turn-1", 1).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["path"], "b.txt");
        let start = turn_start_ref("t", "turn-1");
        let patch = diff(&app, &start, &end, false).unwrap();
        assert!(patch.contains("+++ b/b.txt\n"), "{patch}");
        undo_changes(&app, &start, &end).unwrap();
        assert_eq!(repo.read("app/b.txt").unwrap(), "one\n");
        assert_eq!(repo.read("a.txt").unwrap(), "someone else's\n");
    }

    #[test]
    fn undo_takes_back_one_turn_and_keeps_later_edits() {
        let repo = Repo::new();
        repo.write("mine.txt", "mine\n");
        repo.turn(1, |repo| {
            repo.write("a.txt", "one\n2\n3\n4\n5\n6\n7\n8\n9\n");
            repo.write("made.txt", "made\n");
        });
        // The user keeps working, next to what the turn changed.
        repo.write("a.txt", "one\n2\n3\n4\n5\n6\n7\n8\nnine\n");
        repo.write("mine.txt", "mine, edited\n");
        repo.undo(1).unwrap();
        assert_eq!(
            repo.read("a.txt").unwrap(),
            "1\n2\n3\n4\n5\n6\n7\n8\nnine\n"
        );
        assert_eq!(repo.read("mine.txt").unwrap(), "mine, edited\n");
        assert!(repo.read("made.txt").is_none());
    }

    #[test]
    fn undo_that_conflicts_changes_nothing() {
        let repo = Repo::new();
        repo.turn(1, |repo| {
            repo.write("a.txt", "one\n2\n3\n4\n5\n6\n7\n8\n9\n");
            repo.write("made.txt", "made\n");
        });
        repo.write("a.txt", "ONE\n2\n3\n4\n5\n6\n7\n8\n9\n");
        let error = repo.undo(1).unwrap_err();
        assert!(error.starts_with("Undo could not be applied"), "{error}");
        assert_eq!(repo.read("a.txt").unwrap(), "ONE\n2\n3\n4\n5\n6\n7\n8\n9\n");
        assert_eq!(repo.read("made.txt").unwrap(), "made\n");
    }

    #[test]
    fn a_restore_brings_back_every_file() {
        let repo = Repo::new();
        repo.write(".gitignore", "ignored\n");
        repo.write("ignored", "kept\n");
        repo.write("mine.txt", "mine\n");
        repo.turn(1, |repo| {
            std::fs::remove_file(repo.dir().join("a.txt")).unwrap();
            repo.write("mine.txt", "changed\n");
            repo.write("deep/made.txt", "made\n");
        });
        let rescue = rescue_ref("t");
        restore_with_rescue(repo.dir(), &turn_ref("t", 0), &rescue).unwrap();
        assert!(repo.read("a.txt").is_some());
        assert_eq!(repo.read("mine.txt").unwrap(), "mine\n");
        assert_eq!(repo.read("ignored").unwrap(), "kept\n");
        assert!(repo.read("deep/made.txt").is_none());
        // What was there can still be brought back.
        restore(repo.dir(), &rescue).unwrap();
        assert_eq!(repo.read("deep/made.txt").unwrap(), "made\n");

        let error = restore_with_rescue(repo.dir(), &turn_ref("t", 9), &rescue_ref("t"));
        assert!(error.unwrap_err().contains("was put back"));
        assert_eq!(repo.read("mine.txt").unwrap(), "changed\n");
    }

    #[test]
    fn a_folder_inside_a_repository_undoes_its_files() {
        let repo = Repo::new();
        repo.write("sub/b.txt", "b\n");
        let sub = repo.dir().join("sub");
        capture_turn_start(&sub, "t", "x", 1, &AtomicBool::new(false)).unwrap();
        repo.write("sub/b.txt", "bb\n");
        capture_turn_end(&sub, "t", "x", 1).unwrap();
        undo_changes(&sub, &turn_start_ref("t", "x"), &turn_ref("t", 1)).unwrap();
        assert_eq!(repo.read("sub/b.txt").unwrap(), "b\n");
    }
}
