//! Native Git operations for `saint-server` (Phase 1 hot-path offload).

use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};
use thiserror::Error;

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

fn run_git(cwd: &Path, args: &[&str]) -> Result<String, GitError> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("LC_ALL", "C")
        .output()?;
    if !output.status.success() {
        return Err(GitError::CommandFailed {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

pub fn git_status(cwd: &Path) -> Result<GitStatusSummary, GitError> {
    let stdout = run_git(cwd, &["status", "--porcelain=v2", "--branch"])?;
    let mut branch = None;
    let mut upstream = None;
    let mut ahead = 0u32;
    let mut behind = 0u32;
    let mut staged = 0u32;
    let mut unstaged = 0u32;
    let mut untracked = 0u32;
    let mut entries = Vec::new();

    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("# branch.head ") {
            if rest != "(detached)" {
                branch = Some(rest.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("# branch.upstream ") {
            upstream = Some(rest.to_string());
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            for token in rest.split_whitespace() {
                if let Some(a) = token.strip_prefix('+') {
                    ahead = a.parse().unwrap_or(0);
                } else if let Some(b) = token.strip_prefix('-') {
                    behind = b.parse().unwrap_or(0);
                }
            }
        } else if let Some(path) = line.strip_prefix("? ") {
            untracked += 1;
            entries.push(GitStatusEntry {
                path: path.to_string(),
                status: "untracked".to_string(),
            });
        } else if line.starts_with("1 ") || line.starts_with("2 ") {
            let mut parts = line.splitn(9, ' ');
            let _tag = parts.next();
            let xy = parts.next().unwrap_or("..");
            let bytes = xy.as_bytes();
            if bytes.first().copied().unwrap_or(b'.') != b'.' {
                staged += 1;
            }
            if bytes.get(1).copied().unwrap_or(b'.') != b'.' {
                unstaged += 1;
            }
            if let Some(path_part) = parts.last() {
                let path = path_part.split('\t').next().unwrap_or(path_part);
                entries.push(GitStatusEntry {
                    path: path.to_string(),
                    status: xy.to_string(),
                });
            }
        }
    }

    Ok(GitStatusSummary {
        branch,
        upstream,
        ahead,
        behind,
        staged,
        unstaged,
        untracked,
        entries,
    })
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

        let _ = std::fs::remove_dir_all(&dir);
    }
}
