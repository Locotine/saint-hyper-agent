//! Ownership proofs for worktrees the agent gateway creates (TypeScript `GitCore`
//! `recordWorktreeOwnership` / `verifyWorktreeOwnership` and their helpers).
//!
//! A created worktree gets a marker in its linked Git admin directory. Compensation and startup
//! recovery remove a worktree only when the marker, branch, HEAD and working-tree state still
//! match the proof stored with the operation, so they never delete work a person added since.
//! The marker name, its JSON fields and the state hash match TypeScript, so either server can
//! verify a proof the other recorded.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// TypeScript `WORKTREE_OWNERSHIP_MARKER`.
const OWNERSHIP_MARKER: &str = "saint-agent-gateway-owner.json";

/// TypeScript `GitWorktreeOwnershipProof`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OwnershipProof {
    pub token: String,
    pub git_dir: String,
    pub branch: Option<String>,
    pub head: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_hash: Option<String>,
}

struct WorktreeIdentity {
    git_dir: String,
    branch: Option<String>,
    head: String,
    clean: bool,
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    saint_git::run_git_with_env(cwd, args, None).map_err(|e| e.to_string())
}

fn read_identity(path: &Path) -> Result<WorktreeIdentity, String> {
    let raw_git_dir = git(path, &["rev-parse", "--absolute-git-dir"])?;
    let branch = git(path, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty());
    let head = git(path, &["rev-parse", "--verify", "HEAD"])?
        .trim()
        .to_string();
    let status = git(
        path,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    let git_dir = std::fs::canonicalize(raw_git_dir.trim())
        .map_err(|e| format!("could not canonicalize the linked worktree Git directory: {e}"))?
        .to_string_lossy()
        .to_string();
    Ok(WorktreeIdentity {
        git_dir,
        branch,
        head,
        clean: status.is_empty(),
    })
}

/// TypeScript `parseNullSeparatedPaths`: relative paths that stay inside the checkout.
fn null_separated_paths(stdout: &str) -> Vec<String> {
    stdout
        .split('\0')
        .filter(|entry| {
            !entry.is_empty()
                && !Path::new(entry).is_absolute()
                && !entry.split(['/', '\\']).any(|part| part == "..")
        })
        .map(ToString::to_string)
        .collect()
}

/// TypeScript `listWorktreeTransferPaths`: untracked files plus `.worktreeinclude` matches.
pub(crate) fn transfer_paths(cwd: &Path) -> Result<Vec<String>, String> {
    let mut paths = null_separated_paths(&git(
        cwd,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?);
    if cwd.join(".worktreeinclude").is_file() {
        paths.extend(null_separated_paths(&git(
            cwd,
            &[
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-from=.worktreeinclude",
                "-z",
            ],
        )?));
    }
    // JavaScript sorts by UTF-16 code units.
    paths.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    paths.dedup();
    Ok(paths)
}

/// TypeScript `readWorktreeStateHash`: staged and unstaged diffs plus every transferable file.
fn state_hash(cwd: &Path) -> Result<String, String> {
    let staged = git(
        cwd,
        &[
            "diff",
            "--cached",
            "--binary",
            "--full-index",
            "--no-ext-diff",
            "--no-textconv",
            "HEAD",
            "--",
        ],
    )?;
    let unstaged = git(
        cwd,
        &[
            "diff",
            "--binary",
            "--full-index",
            "--no-ext-diff",
            "--no-textconv",
            "--",
        ],
    )?;
    let mut hash = Sha256::new();
    hash.update(b"staged\0");
    hash.update(staged.as_bytes());
    hash.update(b"unstaged\0");
    hash.update(unstaged.as_bytes());
    for relative in transfer_paths(cwd)? {
        let absolute = cwd.join(&relative);
        let entry = std::fs::symlink_metadata(&absolute).map_err(|e| e.to_string())?;
        hash.update(b"path\0");
        hash.update(relative.as_bytes());
        hash.update(b"\0");
        if entry.file_type().is_symlink() {
            let target = std::fs::read_link(&absolute).map_err(|e| e.to_string())?;
            hash.update(b"symlink\0");
            hash.update(target.to_string_lossy().as_bytes());
        } else if entry.is_file() {
            hash.update(b"file\0");
            hash.update(std::fs::read(&absolute).map_err(|e| e.to_string())?);
        } else {
            hash.update(b"other\0");
            hash.update(file_mode(&entry).to_string().as_bytes());
        }
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(unix)]
fn file_mode(entry: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;
    entry.mode()
}

#[cfg(not(unix))]
fn file_mode(_entry: &std::fs::Metadata) -> u32 {
    0
}

fn describe(branch: Option<&str>) -> String {
    branch.map_or_else(|| "detached HEAD".to_string(), |b| format!("branch {b}"))
}

/// TypeScript `recordWorktreeOwnership`: writes the marker once and returns its proof.
pub(crate) fn record(
    path: &Path,
    branch: Option<&str>,
    token: &str,
) -> Result<OwnershipProof, String> {
    let identity = read_identity(path)?;
    if identity.branch.as_deref() != branch {
        return Err(format!(
            "Expected {}, found {}.",
            describe(branch),
            describe(identity.branch.as_deref())
        ));
    }
    let proof = OwnershipProof {
        token: token.to_string(),
        git_dir: identity.git_dir,
        branch: identity.branch,
        head: identity.head,
        state_hash: Some(state_hash(path)?),
    };
    let marker = Path::new(&proof.git_dir).join(OWNERSHIP_MARKER);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let text = serde_json::to_string(&proof).map_err(|e| e.to_string())?;
    options
        .open(&marker)
        .and_then(|mut file| std::io::Write::write_all(&mut file, text.as_bytes()))
        .map_err(|e| format!("could not persist the linked worktree ownership marker: {e}"))?;
    Ok(proof)
}

/// TypeScript `verifyWorktreeOwnership`: `Ok(None)` when the worktree is still exactly the one
/// the proof describes, otherwise the reason it is not.
pub(crate) fn verify(path: &Path, proof: &OwnershipProof) -> Result<Option<&'static str>, String> {
    let identity = read_identity(path)?;
    if identity.git_dir != proof.git_dir {
        return Ok(Some("linked worktree Git directory changed"));
    }
    let marker_path = Path::new(&identity.git_dir).join(OWNERSHIP_MARKER);
    let text = match std::fs::read_to_string(&marker_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some("ownership marker is missing"));
        }
        Err(e) => {
            return Err(format!(
                "could not read the linked worktree ownership marker: {e}"
            ))
        }
    };
    let Ok(marker) = serde_json::from_str::<Value>(&text) else {
        return Ok(Some("ownership marker is invalid"));
    };
    let Some(fields) = marker.as_object() else {
        return Ok(Some("ownership marker does not match"));
    };
    let same = |key: &str, expected: Value| fields.get(key) == Some(&expected);
    let state_matches = match &proof.state_hash {
        None => !fields.contains_key("stateHash"),
        Some(hash) => same("stateHash", Value::from(hash.as_str())),
    };
    if !same("token", Value::from(proof.token.as_str()))
        || !same("gitDir", Value::from(proof.git_dir.as_str()))
        || !same(
            "branch",
            proof.branch.clone().map_or(Value::Null, Value::from),
        )
        || !same("head", Value::from(proof.head.as_str()))
        || !state_matches
    {
        return Ok(Some("ownership marker does not match"));
    }
    if identity.branch != proof.branch {
        return Ok(Some("worktree branch changed"));
    }
    if identity.head != proof.head {
        return Ok(Some("worktree HEAD changed"));
    }
    match &proof.state_hash {
        None if !identity.clean => Ok(Some("worktree has uncommitted changes")),
        None => Ok(None),
        Some(hash) if &state_hash(path)? != hash => Ok(Some("worktree state changed")),
        Some(_) => Ok(None),
    }
}

/// TypeScript `deleteBranchIfUnchanged`: deletes the branch only while it still points at
/// `expected_head`.
pub(crate) fn delete_branch_if_unchanged(
    cwd: &Path,
    branch: &str,
    expected_head: &str,
) -> Result<(), String> {
    git(
        cwd,
        &[
            "update-ref",
            "-d",
            &format!("refs/heads/{branch}"),
            expected_head,
        ],
    )
    .map(|_| ())
}

/// TypeScript `parseGitHubRepositoryNameWithOwnerFromRemoteUrl`.
pub(crate) fn github_name_with_owner_from_remote(url: &str) -> Option<String> {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        regex::Regex::new(r"(?i)^(?:git@github\.com:|ssh://git@github\.com/|https://github\.com/|git://github\.com/)([^/\s]+/[^/\s]+?)(?:\.git)?/?$").expect("valid pattern")
    });
    let name = pattern
        .captures(url.trim())?
        .get(1)?
        .as_str()
        .trim()
        .to_string();
    crate::pr_auto_fix::is_valid_github_repo_name_with_owner(&name).then_some(name)
}

/// TypeScript `parseGitHubRepositoryNameWithOwnerFromPullRequestUrl`.
pub(crate) fn github_name_with_owner_from_pull_request(url: &str) -> Option<String> {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        regex::Regex::new(r"(?i)^https?://github\.com/([^/\s]+)/([^/\s]+)/pull/\d+(?:[/?#].*)?$")
            .expect("valid pattern")
    });
    let captures = pattern.captures(url.trim())?;
    let name = format!("{}/{}", captures[1].trim(), captures[2].trim());
    crate::pr_auto_fix::is_valid_github_repo_name_with_owner(&name).then_some(name)
}

/// TypeScript `resolvePrimaryRemoteName`: `origin`, else the first remote.
fn primary_remote(cwd: &Path) -> Result<String, String> {
    let remotes = git(cwd, &["remote"])?;
    let names: Vec<&str> = remotes
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if names.contains(&"origin") {
        return Ok("origin".to_string());
    }
    names
        .first()
        .map(|name| (*name).to_string())
        .ok_or_else(|| "No git remote is configured for this repository.".to_string())
}

/// TypeScript `fetchPullRequestCommit`: fetches the pull request head from the primary remote
/// and returns its commit.
pub(crate) fn fetch_pull_request_commit(
    cwd: &Path,
    number: u64,
    expected_repository: Option<&str>,
    env: Option<&std::collections::HashMap<String, String>>,
) -> Result<String, String> {
    let remote = primary_remote(cwd)?;
    if let Some(expected) = expected_repository {
        let url = git(cwd, &["remote", "get-url", &remote])?;
        let actual = github_name_with_owner_from_remote(&url);
        if actual.as_deref().map(str::to_lowercase) != Some(expected.to_lowercase()) {
            return Err(format!(
                "Pull request URL targets {expected}, but remote {remote} targets {}.",
                actual.as_deref().unwrap_or("a non-GitHub repository")
            ));
        }
    }
    saint_git::run_git_with_env(
        cwd,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            &remote,
            &format!("refs/pull/{number}/head"),
        ],
        env,
    )
    .map_err(|e| e.to_string())?;
    Ok(git(cwd, &["rev-parse", "--verify", "FETCH_HEAD^{commit}"])?
        .trim()
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(cwd: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn a_proof_holds_until_the_worktree_changes() {
        let tmp = std::env::temp_dir().join(format!("saint-own-{}", uuid::Uuid::new_v4()));
        let repo = tmp.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-q", "-m", "init"]);
        let wt = tmp.join("wt");
        run(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "saint/abcd1234",
                wt.to_str().unwrap(),
                "HEAD",
            ],
        );

        assert_eq!(
            record(&wt, None, "tok").unwrap_err(),
            "Expected detached HEAD, found branch saint/abcd1234."
        );
        let proof = record(&wt, Some("saint/abcd1234"), "tok").unwrap();
        assert!(proof.state_hash.is_some());
        assert!(
            record(&wt, Some("saint/abcd1234"), "tok2").is_err(),
            "marker is written once"
        );
        assert_eq!(verify(&wt, &proof).unwrap(), None);

        let mut other = proof.clone();
        other.token = "x".into();
        assert_eq!(
            verify(&wt, &other).unwrap(),
            Some("ownership marker does not match")
        );

        std::fs::write(wt.join("new.txt"), "n").unwrap();
        assert_eq!(verify(&wt, &proof).unwrap(), Some("worktree state changed"));
        std::fs::remove_file(wt.join("new.txt")).unwrap();
        assert_eq!(verify(&wt, &proof).unwrap(), None);

        run(
            &repo,
            &["worktree", "remove", "--force", wt.to_str().unwrap()],
        );
        std::fs::write(repo.join("b.txt"), "b").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-q", "-m", "second"]);
        let other_head = git(&repo, &["rev-parse", "HEAD"]).unwrap();
        delete_branch_if_unchanged(&repo, "saint/abcd1234", other_head.trim()).unwrap_err();
        delete_branch_if_unchanged(&repo, "saint/abcd1234", &proof.head).unwrap();
        assert!(git(
            &repo,
            &["rev-parse", "--verify", "refs/heads/saint/abcd1234"]
        )
        .is_err());
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn github_identities_parse_like_typescript() {
        let remote = github_name_with_owner_from_remote;
        assert_eq!(remote("git@github.com:a/b.git").as_deref(), Some("a/b"));
        assert_eq!(remote("https://GitHub.com/a/b/").as_deref(), Some("a/b"));
        assert_eq!(remote("ssh://git@github.com/a/b").as_deref(), Some("a/b"));
        assert_eq!(remote("https://gitlab.com/a/b"), None);
        let pr = github_name_with_owner_from_pull_request;
        assert_eq!(
            pr("https://github.com/a/b/pull/12?x=1").as_deref(),
            Some("a/b")
        );
        assert_eq!(pr("http://github.com/a/b/pull/12").as_deref(), Some("a/b"));
        assert_eq!(pr("https://github.com/-a/b/pull/12"), None);
    }
}
