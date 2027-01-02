//! Native Git operations for `saint-server` (Phase 1 hot-path offload).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};
use thiserror::Error;

mod diff;
pub use diff::*;

#[derive(Debug, Error)]
pub enum GitError {
    #[error("git command failed to spawn: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("git exited with status {code:?}: {stderr}")]
    CommandFailed { code: Option<i32>, stderr: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitStatusEntry {
    pub path: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitStatusSummary {
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub staged: u32,
    pub unstaged: u32,
    pub untracked: u32,
    pub entries: Vec<GitStatusEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitBranchInfo {
    pub name: String,
    pub current: bool,
    pub upstream: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitBranchDetailed {
    pub name: String,
    pub is_remote: bool,
    pub remote_name: Option<String>,
    pub current: bool,
    pub is_default: bool,
    pub worktree_path: Option<String>,
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<String, GitError> {
    run_git_with_env(cwd, args, None)
}

pub fn run_git_with_env(
    cwd: &Path,
    args: &[&str],
    extra_env: Option<&HashMap<String, String>>,
) -> Result<String, GitError> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(cwd).env("LC_ALL", "C");
    if let Some(env_map) = extra_env {
        for (k, v) in env_map {
            cmd.env(k, v);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let output = cmd.output()?;
    if !output.status.success() {
        return Err(GitError::CommandFailed {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// PR base branch recorded for `branch` by `gh` (`branch.<name>.gh-merge-base`), if set.
pub fn git_configured_pr_base_branch(cwd: &Path, branch: &str) -> Option<String> {
    let key = format!("branch.{branch}.gh-merge-base");
    run_git(cwd, &["config", "--get", &key])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn git_has_origin_remote(cwd: &Path) -> bool {
    run_git(cwd, &["remote", "get-url", "origin"])
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

/// Lines added and removed per file. `new_files` are the files git does not track that the caller
/// shows: status lists a new folder as one entry, and reading everything inside it is wasted.
pub fn git_per_file_numstat<'a>(
    cwd: &Path,
    new_files: impl IntoIterator<Item = &'a str>,
) -> HashMap<String, (u32, u32)> {
    let mut map: HashMap<String, (u32, u32)> = HashMap::new();
    let parse_z_numstat = |raw: &str, out: &mut HashMap<String, (u32, u32)>| {
        let mut iter = raw.split('\0');
        while let Some(part) = iter.next() {
            if part.is_empty() {
                continue;
            }
            let mut cols = part.splitn(3, '\t');
            let ins = cols.next().unwrap_or("0").parse::<u32>().unwrap_or(0);
            let del = cols.next().unwrap_or("0").parse::<u32>().unwrap_or(0);
            let Some(path_field) = cols.next() else {
                continue;
            };
            // In `-z --numstat`, renames emit empty path_field followed by NUL-separated old + new paths.
            let target_path = if path_field.is_empty() {
                let _old = iter.next();
                iter.next().unwrap_or("")
            } else {
                path_field
            };
            if !target_path.is_empty() {
                let entry = out.entry(target_path.to_string()).or_insert((0, 0));
                entry.0 = entry.0.saturating_add(ins);
                entry.1 = entry.1.saturating_add(del);
            }
        }
    };
    if run_git(cwd, &["rev-parse", "--verify", "HEAD"]).is_ok() {
        let out = run_git(cwd, &["diff", "HEAD", "--numstat", "--relative", "-z"]).unwrap_or_default();
        parse_z_numstat(&out, &mut map);
    } else {
        let staged = run_git(cwd, &["diff", "--cached", "--numstat", "--relative", "-z"]).unwrap_or_default();
        let unstaged = run_git(cwd, &["diff", "--numstat", "--relative", "-z"]).unwrap_or_default();
        parse_z_numstat(&staged, &mut map);
        parse_z_numstat(&unstaged, &mut map);
    }
    for rel in new_files {
        let full = cwd.join(rel);
        if let Ok(meta) = std::fs::metadata(&full) {
            if meta.is_file() && meta.len() <= 2 * 1024 * 1024 {
                if let Ok(bytes) = std::fs::read(&full) {
                    if !bytes.contains(&0) {
                        let lines = bytes.iter().filter(|&&b| b == b'\n').count() as u32
                            + u32::from(!bytes.is_empty() && *bytes.last().unwrap_or(&b'\n') != b'\n');
                        let entry = map.entry(rel.to_string()).or_insert((0, 0));
                        entry.0 = entry.0.saturating_add(lines);
                    }
                }
            }
        }
    }
    map
}

pub fn git_worktree_branches(cwd: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(out) = run_git(cwd, &["worktree", "list", "--porcelain"]) else {
        return map;
    };
    let mut cur_path: Option<String> = None;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            cur_path = Some(p.trim().to_string());
        } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
            if let Some(ref p) = cur_path {
                map.insert(b.trim().to_string(), p.clone());
            }
        } else if line.trim().is_empty() {
            cur_path = None;
        }
    }
    map
}

pub fn git_default_branch_name(cwd: &Path) -> Option<String> {
    if let Ok(sym) = run_git(cwd, &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"]) {
        let trimmed = sym.trim();
        if let Some(short) = trimmed.strip_prefix("origin/") {
            if !short.is_empty() {
                return Some(short.to_string());
            }
        }
    }
    for candidate in ["main", "master"] {
        if run_git(cwd, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{candidate}")]).is_ok() {
            return Some(candidate.to_string());
        }
    }
    None
}

/// Default branch of `remote`, read from its `refs/remotes/<remote>/HEAD` symbolic ref.
/// Unlike [`git_default_branch_name`] there is no local `main`/`master` guess: a repo
/// without that remote HEAD has no default branch.
pub fn git_remote_default_branch(cwd: &Path, remote: &str) -> Option<String> {
    let head_ref = format!("refs/remotes/{remote}/HEAD");
    let out = run_git(cwd, &["symbolic-ref", &head_ref]).ok()?;
    let prefix = format!("refs/remotes/{remote}/");
    out.trim()
        .strip_prefix(&prefix)
        .filter(|name| !name.is_empty())
        .map(ToString::to_string)
}

/// Committer time (unix seconds) of every local and remote-tracking branch tip.
fn git_branch_recency(cwd: &Path) -> HashMap<String, i64> {
    let mut map = HashMap::new();
    let Ok(out) = run_git(
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname:short)%09%(committerdate:unix)",
            "refs/heads",
            "refs/remotes",
        ],
    ) else {
        return map;
    };
    for line in out.lines() {
        let mut parts = line.split('\t');
        let name = parts.next().unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let ts = parts
            .next()
            .and_then(|raw| raw.trim().parse::<i64>().ok())
            .unwrap_or(0);
        map.insert(name.to_string(), ts);
    }
    map
}

/// Lists local branches, then remote-tracking branches.
///
/// `is_default` is true only for the local branch that `origin/HEAD` points at. Local
/// branches are ordered current first, then the default branch, then by most recent
/// commit and name; remote branches by most recent commit and name. Worktree paths that
/// no longer exist on disk are dropped.
pub fn git_list_branches_detailed(cwd: &Path) -> Result<Vec<GitBranchDetailed>, GitError> {
    let local_out = run_git(
        cwd,
        &[
            "for-each-ref",
            "--format=%(HEAD)\t%(refname:short)",
            "refs/heads",
        ],
    )?;
    let wt_map = git_worktree_branches(cwd);
    let default_name = git_remote_default_branch(cwd, "origin");
    let recency = git_branch_recency(cwd);
    let last_commit = |name: &str| recency.get(name).copied().unwrap_or(0);

    let mut local = Vec::new();
    for line in local_out.lines() {
        let mut parts = line.split('\t');
        let head = parts.next().unwrap_or("");
        let name = parts.next().unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let worktree_path = wt_map
            .get(name)
            .filter(|path| Path::new(path.as_str()).exists())
            .cloned();
        local.push(GitBranchDetailed {
            name: name.to_string(),
            is_remote: false,
            remote_name: None,
            current: head == "*",
            is_default: default_name.as_deref() == Some(name),
            worktree_path,
        });
    }
    let priority = |b: &GitBranchDetailed| {
        if b.current {
            0
        } else if b.is_default {
            1
        } else {
            2
        }
    };
    local.sort_by(|a, b| {
        priority(a)
            .cmp(&priority(b))
            .then_with(|| last_commit(&b.name).cmp(&last_commit(&a.name)))
            .then_with(|| a.name.cmp(&b.name))
    });

    let mut remote = Vec::new();
    if let Ok(remote_out) = run_git(
        cwd,
        &["for-each-ref", "--format=%(refname:short)", "refs/remotes"],
    ) {
        let remote_names: Vec<String> = run_git(cwd, &["remote"])
            .map(|out| {
                out.lines()
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        for line in remote_out.lines() {
            let full = line.trim();
            if full.is_empty() || full.ends_with("/HEAD") || !full.contains('/') {
                continue;
            }
            // Remote names may contain `/`; the longest configured remote prefix wins.
            let remote_name = remote_names
                .iter()
                .filter(|r| {
                    full.strip_prefix(r.as_str())
                        .is_some_and(|rest| rest.len() > 1 && rest.starts_with('/'))
                })
                .max_by_key(|r| r.len())
                .cloned();
            remote.push(GitBranchDetailed {
                name: full.to_string(),
                is_remote: true,
                remote_name,
                current: false,
                is_default: false,
                worktree_path: None,
            });
        }
    }
    remote.sort_by(|a, b| {
        last_commit(&b.name)
            .cmp(&last_commit(&a.name))
            .then_with(|| a.name.cmp(&b.name))
    });

    local.extend(remote);
    Ok(local)
}

pub fn git_current_head_sha(cwd: &Path) -> Option<String> {
    run_git(cwd, &["rev-parse", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn git_publish_branch(
    cwd: &Path,
    branch: &str,
    extra_env: Option<&HashMap<String, String>>,
) -> Result<String, GitError> {
    run_git_with_env(cwd, &["push", "-u", "origin", branch], extra_env)
}

/// Renames the branch checked out in a worktree, to `wanted` or the first `wanted-N` that is
/// free, and returns the name. `None` when another branch is checked out by now. The new name
/// is published only when the old one was.
pub fn git_rename_worktree_branch(
    cwd: &Path,
    old: &str,
    wanted: &str,
    env: &HashMap<String, String>,
) -> Result<Option<String>, GitError> {
    if run_git(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"])?.trim() != old {
        return Ok(None);
    }
    let exists = |name: &str| {
        let name = format!("refs/heads/{name}");
        run_git(cwd, &["show-ref", "--verify", "--quiet", &name]).is_ok()
    };
    let names = (0..=100).map(|n| match n {
        0 => wanted.to_string(),
        n => format!("{wanted}-{n}"),
    });
    let name = names.into_iter().find(|name| !exists(name));
    let name = name.ok_or_else(|| GitError::CommandFailed {
        code: None,
        stderr: format!("No free name like '{wanted}'."),
    })?;
    let remote = run_git(cwd, &["config", "--get", &format!("branch.{old}.remote")])
        .unwrap_or_default()
        .trim()
        .to_string();
    let copy = format!("refs/remotes/{remote}/{old}");
    let published = run_git(cwd, &["show-ref", "--verify", "--quiet", &copy]).is_ok();
    run_git(cwd, &["branch", "-m", "--", old, &name])?;
    if published {
        // The rename stands even when the remote cannot be reached now.
        let _ = git_push_with_env(cwd, Some(&remote), Some(&name), true, Some(env));
    }
    Ok(Some(name))
}

pub fn git_pull_with_env(
    cwd: &Path,
    extra_env: Option<&HashMap<String, String>>,
) -> Result<String, GitError> {
    run_git_with_env(cwd, &["pull", "--ff-only"], extra_env)
}

pub fn git_push_with_env(
    cwd: &Path,
    remote: Option<&str>,
    branch: Option<&str>,
    set_upstream: bool,
    extra_env: Option<&HashMap<String, String>>,
) -> Result<String, GitError> {
    let mut args = vec!["push"];
    if set_upstream {
        args.push("-u");
    }
    if let Some(r) = remote {
        args.push(r);
    }
    if let Some(b) = branch {
        args.push(b);
    }
    run_git_with_env(cwd, &args, extra_env)
}

pub fn git_blame_line_at_rev(
    cwd: &Path,
    relative_path: &str,
    line: u32,
    rev: Option<&str>,
    base: Option<&str>,
) -> Result<String, GitError> {
    let range = format!("{line},{line}");
    let resolved_rev = if base == Some("branch") {
        run_git(cwd, &["merge-base", "HEAD", "@{upstream}"])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        rev.filter(|s| !s.is_empty() && !s.starts_with('-'))
            .map(ToString::to_string)
    };
    let mut args: Vec<&str> = vec!["blame", "-L", &range, "--porcelain"];
    if let Some(ref r) = resolved_rev {
        args.push(r.as_str());
    }
    args.push("--");
    args.push(relative_path);
    run_git(cwd, &args)
}

pub fn git_create_detached_worktree(
    cwd: &Path,
    worktree_path: &str,
    target_ref: &str,
    new_branch: Option<&str>,
    extra_env: Option<&HashMap<String, String>>,
) -> Result<String, GitError> {
    let mut args = vec!["worktree", "add"];
    if let Some(nb) = new_branch.filter(|s| !s.is_empty()) {
        args.push("-b");
        args.push(nb);
        args.push(worktree_path);
        args.push(target_ref);
    } else {
        args.push("--detach");
        args.push(worktree_path);
        args.push(target_ref);
    }
    run_git_with_env(cwd, &args, extra_env)
}

pub const STATUS_ARGS: &[&str] = &["status", "--porcelain=2", "--branch", "-z"];

/// The checked-out branch; `None` when HEAD is detached, an error outside a repository.
pub fn git_current_branch(cwd: &Path) -> Result<Option<String>, GitError> {
    match run_git(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"]) {
        Ok(branch) => Ok(Some(branch.trim().to_string()).filter(|branch| !branch.is_empty())),
        Err(GitError::CommandFailed { code: Some(1), .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The state of the whole checkout, with paths from its top folder.
pub fn git_status(cwd: &Path) -> Result<GitStatusSummary, GitError> {
    Ok(parse_status(&run_git(cwd, STATUS_ARGS)?))
}

/// The state of `cwd` alone, which may be a folder inside the checkout. Like every path that goes
/// to or comes from a workspace, the ones here start at `cwd`, not at the top of the checkout.
pub fn git_workspace_status(cwd: &Path) -> Result<GitStatusSummary, GitError> {
    let prefix = run_git(cwd, &["rev-parse", "--show-prefix"])?;
    let prefix = prefix.strip_suffix('\n').unwrap_or(&prefix);
    if prefix.is_empty() {
        return git_status(cwd);
    }
    let mut args = STATUS_ARGS.to_vec();
    args.extend(["--", "."]);
    let mut status = parse_status(&run_git(cwd, &args)?);
    for entry in &mut status.entries {
        // Git shows a folder without tracked files as itself.
        entry.path = match entry.path.strip_prefix(prefix) {
            Some("") => "./".to_string(),
            Some(path) => path.to_string(),
            None => continue,
        };
    }
    Ok(status)
}

fn parse_status(stdout: &str) -> GitStatusSummary {
    let mut branch = None;
    let mut upstream = None;
    let mut ahead = 0u32;
    let mut behind = 0u32;
    let mut staged = 0u32;
    let mut unstaged = 0u32;
    let mut untracked = 0u32;
    let mut entries = Vec::new();

    let mut records = stdout.split('\0').peekable();
    while let Some(rec) = records.next() {
        if rec.is_empty() {
            continue;
        }
        if let Some(rest) = rec.strip_prefix("# branch.head ") {
            if rest != "(detached)" {
                branch = Some(rest.to_string());
            }
        } else if let Some(rest) = rec.strip_prefix("# branch.upstream ") {
            upstream = Some(rest.to_string());
        } else if let Some(rest) = rec.strip_prefix("# branch.ab ") {
            for token in rest.split_whitespace() {
                if let Some(a) = token.strip_prefix('+') {
                    ahead = a.parse().unwrap_or(0);
                } else if let Some(b) = token.strip_prefix('-') {
                    behind = b.parse().unwrap_or(0);
                }
            }
        } else if let Some(path) = rec.strip_prefix("? ") {
            untracked += 1;
            entries.push(GitStatusEntry {
                path: path.to_string(),
                status: "untracked".to_string(),
            });
        } else if rec.starts_with("1 ") {
            let mut parts = rec.splitn(9, ' ');
            let _tag = parts.next();
            let xy = parts.next().unwrap_or("..");
            let bytes = xy.as_bytes();
            if bytes.first().copied().unwrap_or(b'.') != b'.' {
                staged += 1;
            }
            if bytes.get(1).copied().unwrap_or(b'.') != b'.' {
                unstaged += 1;
            }
            if let Some(path) = parts.last() {
                entries.push(GitStatusEntry {
                    path: path.to_string(),
                    status: xy.to_string(),
                });
            }
        } else if rec.starts_with("2 ") {
            // Rename/copy: 9 header fields + new path, followed by an extra NUL-terminated origPath record.
            let mut parts = rec.splitn(10, ' ');
            let _tag = parts.next();
            let xy = parts.next().unwrap_or("..");
            let bytes = xy.as_bytes();
            if bytes.first().copied().unwrap_or(b'.') != b'.' {
                staged += 1;
            }
            if bytes.get(1).copied().unwrap_or(b'.') != b'.' {
                unstaged += 1;
            }
            if let Some(path) = parts.last() {
                entries.push(GitStatusEntry {
                    path: path.to_string(),
                    status: xy.to_string(),
                });
            }
            // Skip NUL-terminated origPath.
            let _ = records.next();
        } else if rec.starts_with("u ") {
            // Unmerged (conflict): 10 header fields + path.
            let mut parts = rec.splitn(11, ' ');
            let _tag = parts.next();
            let xy = parts.next().unwrap_or("UU");
            staged += 1;
            unstaged += 1;
            if let Some(path) = parts.last() {
                entries.push(GitStatusEntry {
                    path: path.to_string(),
                    status: xy.to_string(),
                });
            }
        }
    }

        GitStatusSummary {
        branch,
        upstream,
        ahead,
        behind,
        staged,
        unstaged,
        untracked,
        entries,
    }
}

pub fn git_list_branches(cwd: &Path) -> Result<Vec<GitBranchInfo>, GitError> {
    let stdout = run_git(
        cwd,
        &[
            "for-each-ref",
            "--format=%(HEAD)\t%(refname:short)\t%(upstream:short)",
            "refs/heads",
        ],
    )?;
    let mut branches = Vec::new();
    for line in stdout.lines() {
        let mut parts = line.split('\t');
        let head = parts.next().unwrap_or("");
        let name = parts.next().unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let upstream = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        branches.push(GitBranchInfo {
            name: name.to_string(),
            current: head == "*",
            upstream,
        });
    }
    Ok(branches)
}

/// Which of `paths`, relative to the folder `dir`, Git ignores: by a `.gitignore`, the
/// repository's `info/exclude` or the user's own list. None outside a repository.
pub fn git_ignored_paths(dir: &Path, paths: &[&str]) -> HashSet<String> {
    const MOST: usize = 16 * 1024 * 1024;
    if paths.is_empty() {
        return HashSet::new();
    }
    // With `./` in front, no name is taken for a pathspec such as `:(top)`.
    let asked: String = paths.iter().map(|path| format!("./{path}\0")).collect();
    // It also fails when nothing is ignored.
    let found = diff::capture(dir, &["check-ignore", "--stdin", "-z"], None, asked.as_bytes(), MOST);
    let found = found.map(|found| found.patch).unwrap_or_default();
    found.split('\0').filter_map(|path| path.strip_prefix("./")).map(str::to_string).collect()
}

pub fn git_is_repo(cwd: &Path) -> bool {
    run_git(cwd, &["rev-parse", "--is-inside-work-tree"])
        .map(|s| s.trim() == "true")
        .unwrap_or(false)
}

pub fn git_init(cwd: &Path) -> Result<(), GitError> {
    run_git(cwd, &["init", "-b", "main"])?;
    Ok(())
}

pub fn git_create_branch(cwd: &Path, branch: &str, start_point: Option<&str>) -> Result<(), GitError> {
    let mut args = vec!["branch", branch];
    if let Some(sp) = start_point {
        args.push(sp);
    }
    run_git(cwd, &args)?;
    Ok(())
}

pub fn git_checkout(cwd: &Path, branch: &str) -> Result<(), GitError> {
    run_git(cwd, &["checkout", branch])?;
    Ok(())
}

pub fn git_pull(cwd: &Path) -> Result<String, GitError> {
    run_git(cwd, &["pull", "--ff-only"])
}

pub fn git_stage_files(cwd: &Path, paths: &[String]) -> Result<(), GitError> {
    if paths.is_empty() {
        run_git(cwd, &["add", "-A", "--", "."])?;
        return Ok(());
    }
    let mut args = vec!["--literal-pathspecs", "add", "--"];
    for p in paths {
        args.push(p.as_str());
    }
    run_git(cwd, &args)?;
    Ok(())
}

pub fn git_unstage_files(cwd: &Path, paths: &[String]) -> Result<(), GitError> {
    if paths.is_empty() {
        run_git(cwd, &["reset", "HEAD", "--", "."])?;
        return Ok(());
    }
    let mut args = vec!["--literal-pathspecs", "reset", "HEAD", "--"];
    for p in paths {
        args.push(p.as_str());
    }
    run_git(cwd, &args)?;
    Ok(())
}

pub fn git_read_file_at_rev(cwd: &Path, rev: &str, relative_path: &str) -> Result<String, GitError> {
    let spec = format!("{rev}:./{relative_path}");
    run_git(cwd, &["show", &spec])
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitFileAtRev {
    pub contents: String,
    /// Commit object id the file was read from, or `"index"` for the staged blob.
    pub resolved_rev: String,
    pub missing: bool,
}

fn file_at_rev_error(message: impl Into<String>) -> GitError {
    GitError::CommandFailed {
        code: None,
        stderr: message.into(),
    }
}

/// Resolves `rev` to a full commit object id (`git rev-parse --verify <rev>^{commit}`).
pub fn git_resolve_commit(cwd: &Path, rev: &str) -> Result<String, GitError> {
    if rev.is_empty() || rev.starts_with('-') {
        return Err(file_at_rev_error(format!(
            "\"{rev}\" is not a valid revision."
        )));
    }
    let spec = format!("{rev}^{{commit}}");
    run_git(
        cwd,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ],
    )
    .ok()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
    .ok_or_else(|| {
        file_at_rev_error(format!(
            "Cannot resolve \"{rev}\" to a commit in this repository."
        ))
    })
}

/// Whether a path is not one inside the workspace, relative to it.
fn escapes_workspace(path: &str) -> bool {
    path.is_empty()
        || path.starts_with(['/', '\\'])
        || Path::new(path).is_absolute()
        || path.split(['/', '\\']).any(|seg| seg == "..")
}

/// Merge base of `HEAD` with its upstream, or with the default branch when there is no
/// upstream. Same base as the `branch` scope of the working-tree diff.
fn git_branch_merge_base(cwd: &Path) -> Option<String> {
    run_git(cwd, &["merge-base", "HEAD", "@{upstream}"])
        .ok()
        .or_else(|| {
            let def = git_default_branch_name(cwd)?;
            run_git(cwd, &["merge-base", "HEAD", &format!("origin/{def}")])
                .ok()
                .or_else(|| run_git(cwd, &["merge-base", "HEAD", &def]).ok())
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Reads `file_path` (workspace-relative) at a revision, the merge base (`base = "branch"`)
/// or the index (`base = "index"`).
///
/// `missing` means the revision resolved but has no blob at that path. A revision that
/// does not resolve, a path outside the workspace, or binary contents are errors.
pub fn git_read_file_at_rev_detailed(
    cwd: &Path,
    rev: Option<&str>,
    base: Option<&str>,
    file_path: &str,
) -> Result<GitFileAtRev, GitError> {
    let normalized = file_path.trim().replace('\\', "/");
    if escapes_workspace(&normalized) {
        return Err(file_at_rev_error(
            "File path must be a workspace-relative path.",
        ));
    }
    let (resolved_rev, blob_ref) = if base == Some("index") {
        ("index".to_string(), format!(":0:./{normalized}"))
    } else {
        let base_rev = if base == Some("branch") {
            git_branch_merge_base(cwd).ok_or_else(|| {
                file_at_rev_error("Cannot resolve a base branch for the current branch diff.")
            })?
        } else {
            rev.map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("HEAD")
                .to_string()
        };
        let sha = git_resolve_commit(cwd, &base_rev)?;
        let blob_ref = format!("{sha}:./{normalized}");
        (sha, blob_ref)
    };
    let Ok(contents) = run_git(cwd, &["cat-file", "blob", &blob_ref]) else {
        return Ok(GitFileAtRev {
            contents: String::new(),
            resolved_rev,
            missing: true,
        });
    };
    if contents.contains('\0') {
        return Err(file_at_rev_error(
            "File at this revision appears to be binary.",
        ));
    }
    Ok(GitFileAtRev {
        contents,
        resolved_rev,
        missing: false,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitInfo {
    pub hash: String,
    pub short_hash: String,
    pub subject: String,
    pub author_name: String,
    pub author_email: String,
    pub authored_at: String,
}

pub fn git_list_recent_commits(cwd: &Path, limit: usize) -> Result<Vec<GitCommitInfo>, GitError> {
    let max_arg = format!("-n{}", limit.clamp(1, 200));
    let out = run_git(
        cwd,
        &[
            "log",
            "--no-show-signature",
            &max_arg,
            "--format=%H\t%h\t%s\t%an\t%ae\t%aI",
        ],
    )?;
    let mut commits = Vec::new();
    for line in out.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 6 {
            commits.push(GitCommitInfo {
                hash: parts[0].to_string(),
                short_hash: parts[1].to_string(),
                subject: parts[2].to_string(),
                author_name: parts[3].to_string(),
                author_email: parts[4].to_string(),
                authored_at: parts[5].to_string(),
            });
        }
    }
    Ok(commits)
}

pub fn git_blame_line(cwd: &Path, relative_path: &str, line: u32) -> Result<String, GitError> {
    let range = format!("{line},{line}");
    run_git(cwd, &["blame", "-L", &range, "--porcelain", "--", relative_path])
}

pub fn git_stash_list(cwd: &Path) -> Result<Vec<String>, GitError> {
    let out = run_git(cwd, &["stash", "list"]).unwrap_or_default();
    Ok(out.lines().map(ToString::to_string).collect())
}

pub fn git_stash_push(cwd: &Path, message: Option<&str>) -> Result<String, GitError> {
    let mut args = vec!["stash", "push", "-u"];
    if let Some(m) = message {
        args.push("-m");
        args.push(m);
    }
    run_git(cwd, &args)
}

pub fn git_stash_drop(cwd: &Path, stash_ref: Option<&str>) -> Result<String, GitError> {
    let mut args = vec!["stash", "drop"];
    if let Some(r) = stash_ref {
        args.push(r);
    }
    run_git(cwd, &args)
}

pub fn git_create_worktree(
    cwd: &Path,
    worktree_path: &str,
    branch: &str,
    new_branch: bool,
    start_point: Option<&str>,
) -> Result<String, GitError> {
    let mut args = vec!["worktree", "add"];
    if new_branch {
        args.push("-b");
        args.push(branch);
        args.push(worktree_path);
        if let Some(sp) = start_point {
            args.push(sp);
        }
    } else {
        args.push(worktree_path);
        args.push(branch);
    }
    run_git(cwd, &args)
}

pub fn git_remove_worktree(cwd: &Path, worktree_path: &str, force: bool) -> Result<String, GitError> {
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(worktree_path);
    run_git(cwd, &args)
}

pub fn git_remove_index_lock(cwd: &Path) -> Result<bool, GitError> {
    let git_dir = run_git(cwd, &["rev-parse", "--git-dir"])?;
    let lock_path = cwd.join(git_dir.trim()).join("index.lock");
    if lock_path.exists() {
        std::fs::remove_file(&lock_path)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

pub fn git_commit(cwd: &Path, message: &str) -> Result<String, GitError> {
    run_git(cwd, &["commit", "-m", message])
}

pub fn git_push(cwd: &Path, remote: Option<&str>, branch: Option<&str>) -> Result<String, GitError> {
    let mut args = vec!["push"];
    if let Some(r) = remote {
        args.push(r);
    }
    if let Some(b) = branch {
        args.push(b);
    }
    run_git(cwd, &args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_status_and_branches_from_temp_repo() {
        let dir = std::env::temp_dir().join(format!("saint-git-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        run_git(&dir, &["init", "-b", "main"]).expect("git init");
        run_git(&dir, &["config", "user.email", "test@saint.local"]).expect("email");
        run_git(&dir, &["config", "user.name", "Saint Test"]).expect("name");
        std::fs::write(dir.join("README.md"), "# test\n").expect("write");
        run_git(&dir, &["add", "README.md"]).expect("add");
        run_git(&dir, &["commit", "-m", "initial"]).expect("commit");
        std::fs::write(dir.join("notes.txt"), "untracked\n").expect("write untracked");

        let status = git_status(&dir).expect("status");
        assert_eq!(status.branch.as_deref(), Some("main"));
        assert_eq!(status.untracked, 1);
        assert_eq!(status.staged, 0);
        assert_eq!(status.entries.len(), 1);
        assert_eq!(status.entries[0].path, "notes.txt");

        let branches = git_list_branches(&dir).expect("branches");
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].name, "main");
        assert!(branches[0].current);

        // Git reports on any signature, valid or not, in front of a commit when asked to show it.
        let commit = run_git(&dir, &["cat-file", "commit", "HEAD"]).expect("commit");
        let signature = "\ngpgsig -----BEGIN SSH SIGNATURE-----\n AAAA\n -----END SSH SIGNATURE-----\n\n";
        let signed = commit.replacen("\n\n", signature, 1) + "\n";
        std::fs::write(dir.join(".git/signed"), signed).expect("write signed");
        let id = run_git(&dir, &["hash-object", "-t", "commit", "-w", ".git/signed"]).expect("id");
        run_git(&dir, &["update-ref", "HEAD", id.trim()]).expect("signed head");
        run_git(&dir, &["config", "log.showSignature", "true"]).expect("show signatures");
        let commits = git_list_recent_commits(&dir, 5).expect("commits");
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].hash, id.trim());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A project may be a folder inside a repository. What git reports there must work as input.
    #[test]
    fn paths_in_a_folder_of_a_repository_start_at_that_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let app = root.join("packages/app");
        std::fs::create_dir_all(&app).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "test@saint.local"],
            &["config", "user.name", "Saint Test"],
        ] {
            run_git(root, args).unwrap();
        }
        for file in ["outside.txt", "packages/app/old.txt", "packages/app/[a].txt"] {
            std::fs::write(root.join(file), "one\n").unwrap();
        }
        run_git(root, &["add", "-A"]).unwrap();
        run_git(root, &["commit", "-q", "-m", "c"]).unwrap();
        for file in ["outside.txt", "packages/app/old.txt", "packages/app/[a].txt"] {
            std::fs::write(root.join(file), "one\ntwo\n").unwrap();
        }
        for file in ["outside new.txt", "packages/app/new.txt", "packages/app/a.txt"] {
            std::fs::write(root.join(file), "new\n").unwrap();
        }
        let files = |status: GitStatusSummary| -> Vec<String> {
            status.entries.into_iter().map(|entry| entry.path).collect()
        };
        let changed = files(git_workspace_status(&app).unwrap());
        assert_eq!(changed, ["[a].txt", "old.txt", "a.txt", "new.txt"]);
        assert_eq!(files(git_status(&app).unwrap()).len(), 6);

        let lines = git_per_file_numstat(&app, ["a.txt", "new.txt"]);
        assert_eq!(lines.len(), 4);
        // Only the new files asked for are read.
        assert_eq!(git_per_file_numstat(&app, []).len(), 2);
        let patch = git_read_working_tree_diff(&app, "workingTree", None, None, 10_000).unwrap();
        assert!(!patch.patch.contains("outside"), "{}", patch.patch);
        let stats = git_working_tree_diff_stats(&app, "workingTree", None).unwrap();
        assert_eq!((stats.files_changed, stats.insertions), (4, 4));
        for file in &changed {
            assert_eq!(lines[file], (1, 0));
            assert!(patch.patch.contains(&format!(" b/{file}\n")), "{}", patch.patch);
            let one = git_read_working_tree_diff(&app, "workingTree", None, Some(file), 10_000);
            assert!(one.unwrap().patch.contains(&format!(" b/{file}\n")));
        }
        for base in [None, Some("index")] {
            let old = git_read_file_at_rev_detailed(&app, None, base, "old.txt").unwrap();
            assert_eq!((old.contents.as_str(), old.missing), ("one\n", false));
        }

        let staged = || run_git(root, &["diff", "--cached", "--name-only"]).unwrap();
        // A name that is also a pattern stages itself, not what it matches.
        git_stage_files(&app, &changed[..1]).unwrap();
        assert_eq!(staged(), "packages/app/[a].txt\n");
        git_unstage_files(&app, &changed[..1]).unwrap();
        assert_eq!(staged(), "");
        git_stage_files(&app, &[]).unwrap();
        assert_eq!(staged().lines().count(), 4);
        run_git(root, &["add", "outside.txt"]).unwrap();
        git_unstage_files(&app, &[]).unwrap();
        assert_eq!(staged(), "outside.txt\n");
    }
}
