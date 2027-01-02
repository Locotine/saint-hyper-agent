//! Diffs of the working tree, new files included (TypeScript `GitCore.readWorkingTreePatch` and
//! its staged, unstaged, branch and ref variants).

use std::{
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
};

use crate::{git_branch_merge_base, git_resolve_commit, run_git, GitError};

/// The tree without files, which every repository knows.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const PATCH: &[&str] = &[
    // Emit UTF-8 paths verbatim instead of octal-escaped (e.g. Vietnamese filenames).
    "-c",
    "core.quotePath=false",
        "diff",
    // The workspace may be a folder inside the repository.
    "--relative",
    "--patch",
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];
const NUMSTAT: &[&str] = &[
    "-c",
    "core.quotePath=false",
        "diff",
    "--relative",
    "--numstat",
    "--no-color",
    "--no-ext-diff",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitPatch {
    pub patch: String,
    /// The diff is longer than the limit, and `patch` is its start.
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GitDiffStats {
    pub files_changed: u32,
    pub insertions: u32,
    pub deletions: u32,
}

fn failure(message: impl Into<String>) -> GitError {
    GitError::CommandFailed {
        code: None,
        stderr: message.into(),
    }
}

/// Runs git and keeps at most `limit` bytes of what it prints.
pub(crate) fn capture(
    cwd: &Path,
    args: &[&str],
    index: Option<&Path>,
    input: &[u8],
    limit: usize,
) -> Result<GitPatch, GitError> {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(cwd)
        // An agent may be using the index right now.
        .envs([("LC_ALL", "C"), ("GIT_OPTIONAL_LOCKS", "0")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut out = Vec::new();
    let (read, said) = std::thread::scope(|scope| {
        scope.spawn(move || stdin.write_all(input));
        let said = scope.spawn(move || {
            let mut said = Vec::new();
            let _ = stderr.read_to_end(&mut said);
            said
        });
        let read = (&mut stdout).take(limit as u64 + 1).read_to_end(&mut out);
        let truncated = out.len() > limit;
        if truncated || read.is_err() {
            let _ = child.kill();
        }
        drop(stdout);
        (read, said.join().unwrap_or_default())
    });
    let status = child.wait()?;
    read?;
    let truncated = out.len() > limit;
    if !truncated && !status.success() {
        return Err(GitError::CommandFailed {
            code: status.code(),
            stderr: String::from_utf8_lossy(&said).trim().to_string(),
        });
    }
    out.truncate(limit);
    if truncated {
        // Not in the middle of a character.
        while out.last().is_some_and(|byte| byte & 0xC0 == 0x80) {
            out.pop();
        }
        out.pop();
    }
    Ok(GitPatch {
        patch: String::from_utf8_lossy(&out).into_owned(),
        truncated,
    })
}

/// Runs a git command that prints a diff and keeps at most `limit` bytes of it.
pub fn git_diff_output(cwd: &Path, args: &[&str], limit: usize) -> Result<GitPatch, GitError> {
    capture(cwd, args, None, &[], limit)
}

/// What a scope compares the working tree with, and whether files git does not track belong to it.
fn compared(
    cwd: &Path,
    scope: &str,
    compare_ref: Option<&str>,
) -> Result<(Vec<String>, bool), GitError> {
    Ok(match scope {
        "staged" => (vec!["--cached".into()], false),
        "unstaged" => (Vec::new(), true),
        "branch" => {
            let base = git_branch_merge_base(cwd).ok_or_else(|| {
                failure("Cannot resolve a base branch for the current branch diff.")
            })?;
            (vec!["--minimal".into(), base], true)
        }
        "ref" => {
            let base = compare_ref.map(str::trim).unwrap_or_default();
            (vec![git_resolve_commit(cwd, base)?], true)
        }
        _ => {
            let born = run_git(cwd, &["rev-parse", "--verify", "HEAD"]).is_ok();
            (vec![if born { "HEAD" } else { EMPTY_TREE }.into()], true)
        }
    })
}

/// Files git neither tracks nor ignores. A nested repository is left out, as `git diff` does.
fn untracked(cwd: &Path, file: Option<&str>) -> Result<Vec<String>, GitError> {
    let mut args = vec!["ls-files", "--others", "--exclude-standard", "-z"];
    let literal = file.map(|file| format!(":(literal){file}"));
    if let Some(literal) = &literal {
        args.extend(["--", literal]);
    }
    Ok(run_git(cwd, &args)?
        .split('\0')
        .filter(|file| !file.is_empty() && !file.ends_with('/'))
        .map(ToString::to_string)
        .collect())
}

/// Shows `files` as new files, through an index that holds nothing else. The repository's own
/// index and objects stay as they are.
fn diff_new_files(
    cwd: &Path,
    options: &[&str],
    files: &[String],
    limit: usize,
) -> Result<GitPatch, GitError> {
    let scratch = tempfile::Builder::new().prefix("saint-diff-").tempdir()?;
    let index = scratch.path().join("index");
    let add = [
        "--literal-pathspecs",
        "add",
        "--intent-to-add",
        "--pathspec-from-file=-",
        "--pathspec-file-nul",
    ];
    // One that is gone by now, or that git cannot read, is no reason to hide the others.
    let present: Vec<&String> = files
        .iter()
        .filter(|file| cwd.join(file).symlink_metadata().is_ok())
        .collect();
    if present.is_empty() {
        return Ok(GitPatch::default());
    }
    let mut names = Vec::new();
    for file in present {
        names.extend_from_slice(file.as_bytes());
        names.push(0);
    }
    capture(cwd, &add, Some(&index), &names, limit)?;
    let mut args = options.to_vec();
    args.push("--no-renames");
    capture(cwd, &args, Some(&index), &[], limit)
}

/// The tracked part of a diff and the one of new files.
fn diff_parts(
    cwd: &Path,
    options: &[&str],
    scope: &str,
    compare_ref: Option<&str>,
    file: Option<&str>,
    limit: usize,
) -> Result<[GitPatch; 2], GitError> {
    if run_git(cwd, &["rev-parse", "--is-inside-work-tree"]).is_err() {
        return Ok(Default::default());
    }
    let (base, with_new) = compared(cwd, scope, compare_ref)?;
    let new = if with_new {
        untracked(cwd, file)?
    } else {
        Vec::new()
    };
    let mut args = options.to_vec();
    args.extend(base.iter().map(String::as_str));
    let mut paths = Vec::new();
    if let Some(file) = file {
        paths.push(format!(":(literal){file}"));
        // Alone, the new name of a renamed file would show as an added one.
        let mut renames = vec!["diff", "--relative", "--name-status", "-z", "--diff-filter=R"];
        renames.extend(base.iter().map(String::as_str));
        let renames = run_git(cwd, &renames)?;
        let fields: Vec<&str> = renames.split('\0').collect();
        let source = fields.chunks_exact(3).find(|rename| rename[2] == file);
        paths.extend(source.map(|rename| format!(":(literal){}", rename[1])));
        args.push("--");
        args.extend(paths.iter().map(String::as_str));
    }
    let tracked = capture(cwd, &args, None, &[], limit)?;
    let left = limit.saturating_sub(tracked.patch.len());
    let new = if new.is_empty() {
        GitPatch::default()
    } else if tracked.truncated || left == 0 {
        GitPatch {
            truncated: true,
            ..Default::default()
        }
    } else {
        diff_new_files(cwd, options, &new, left)?
    };
    Ok([tracked, new])
}

/// The diff of `scope`, at most `limit` bytes of it, for one file when `file` is given.
pub fn git_read_working_tree_diff(
    cwd: &Path,
    scope: &str,
    compare_ref: Option<&str>,
    file: Option<&str>,
    limit: usize,
) -> Result<GitPatch, GitError> {
    if file.is_some_and(|file| crate::escapes_workspace(file) || file.contains('\0')) {
        return Err(failure("File path must be a workspace-relative file path."));
    }
    if file.is_some_and(|file| {
        cwd.join(file)
            .symlink_metadata()
            .is_ok_and(|at| at.is_dir())
    }) {
        return Err(failure("A file diff cannot target a directory."));
    }
    let [mut all, new] = diff_parts(cwd, PATCH, scope, compare_ref, file, limit)?;
    if !all.patch.is_empty() && !all.patch.ends_with('\n') && !new.patch.is_empty() {
        all.patch.push('\n');
    }
    all.patch.push_str(&new.patch);
    all.truncated |= new.truncated;
    Ok(all)
}

pub fn git_working_tree_diff_stats(
    cwd: &Path,
    scope: &str,
    compare_ref: Option<&str>,
) -> Result<GitDiffStats, GitError> {
    let parts = diff_parts(cwd, NUMSTAT, scope, compare_ref, None, 10_000_000)?;
    let mut stats = GitDiffStats::default();
    for line in parts.iter().flat_map(|part| part.patch.lines()) {
        // Binary files count as changed, with `-` for both numbers.
        let mut fields = line.splitn(3, '\t').map(|field| field.parse().unwrap_or(0));
        if let (Some(added), Some(deleted), Some(_)) = (fields.next(), fields.next(), fields.next())
        {
            stats.files_changed += 1;
            stats.insertions += added;
            stats.deletions += deleted;
        }
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "test@saint.local"],
            &["config", "user.name", "Saint Test"],
        ] {
            run_git(dir.path(), args).unwrap();
        }
        dir
    }

    fn write(dir: &tempfile::TempDir, file: &str, text: impl AsRef<[u8]>) {
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn commit(dir: &tempfile::TempDir) {
        run_git(dir.path(), &["add", "-A"]).unwrap();
        run_git(dir.path(), &["commit", "-q", "-m", "c"]).unwrap();
    }

    fn diff(dir: &tempfile::TempDir, scope: &str, file: Option<&str>) -> GitPatch {
        git_read_working_tree_diff(dir.path(), scope, None, file, 1_000_000).unwrap()
    }

    #[test]
    fn new_files_show_in_every_scope_but_staged() {
        // A name git would read as a pattern. Windows allows no `*` in names.
        let odd_name = if cfg!(windows) {
            "sub/[a]b.txt"
        } else {
            "sub/[a]*.txt"
        };
        let dir = repo();
        write(&dir, "new before any commit.txt", "one\n");
        assert!(diff(&dir, "workingTree", None).patch.contains("+one"));
        commit(&dir);
        write(&dir, "new before any commit.txt", "two\n");
        write(&dir, odd_name, "Xin chào\n");
        write(&dir, "pixel.bin", [0u8, 1, 2]);
        write(&dir, ".gitignore", "ignored\n");
        write(&dir, "ignored", "secret\n");
        run_git(dir.path(), &["init", "-q", "nested"]).unwrap();
        let index = std::fs::read(dir.path().join(".git/index")).unwrap();
        for scope in ["workingTree", "unstaged", "branch"] {
            let patch = diff(&dir, scope, None).patch;
            assert!(patch.contains("-one\n+two"), "{scope}: {patch}");
            assert!(patch.contains("+Xin chào"), "{scope}: {patch}");
            assert!(patch.contains("b/pixel.bin"), "{scope}: {patch}");
            assert!(!patch.contains("secret") && !patch.contains("nested"));
            let stats = git_working_tree_diff_stats(dir.path(), scope, None).unwrap();
            assert_eq!(stats.files_changed, 4);
            assert_eq!((stats.insertions, stats.deletions), (3, 1));
        }
        assert_eq!(diff(&dir, "staged", None), GitPatch::default());
        let index_after = std::fs::read(dir.path().join(".git/index")).unwrap();
        assert_eq!(index, index_after, "the repository's index is only read");

        let one = diff(&dir, "workingTree", Some(odd_name)).patch;
        assert!(one.contains("+Xin chào") && !one.contains("+two"));
    }

    #[test]
    fn a_renamed_file_keeps_its_old_name_when_shown_alone() {
        let dir = repo();
        write(&dir, "old.txt", "a\nb\nc\nd\ne\nf\n");
        commit(&dir);
        run_git(dir.path(), &["mv", "old.txt", "new.txt"]).unwrap();
        let patch = diff(&dir, "workingTree", Some("new.txt")).patch;
        assert!(patch.contains("rename from old.txt"), "{patch}");
    }

    #[test]
    fn a_long_diff_is_cut_between_characters() {
        let dir = repo();
        write(&dir, "long.txt", "é".repeat(5_000));
        let cut = git_read_working_tree_diff(dir.path(), "workingTree", None, None, 1_001);
        let cut = cut.unwrap();
        assert!(cut.truncated && cut.patch.len() <= 1_001);
        assert!(!cut.patch.contains('\u{FFFD}'));
    }

    #[test]
    fn what_cannot_be_compared_is_an_error_and_no_repository_is_empty() {
        let dir = repo();
        write(&dir, "a.txt", "a\n");
        commit(&dir);
        let read = |scope: &str, base: Option<&str>, file: Option<&str>| {
            git_read_working_tree_diff(dir.path(), scope, base, file, 1_000)
        };
        assert!(read("ref", Some("no-such-branch"), None).is_err());
        assert!(read("ref", Some("--output=x"), None).is_err());
        assert!(read("workingTree", None, Some("../a.txt")).is_err());
        assert!(read("ref", Some("main"), None).unwrap().patch.is_empty());
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(diff(&plain, "workingTree", None), GitPatch::default());
    }
}
