//! `git.preparePullRequestThread`: checks a pull request out for a thread, in the project or
//! in a worktree of its own.
use super::{content, git::Git, lock_repository, pull_request::gh, Failure};
use crate::{
    rpc::projects_and_git::{
        default_worktree_path, fetch_gh_pr_view, map_gh_resolved_pr, parse_github_remote,
    },
    rpc_ws::RpcError,
    AppState,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

const OPERATION: &str = "preparePullRequestThread";
const GH_LIMIT: Duration = Duration::from_secs(30);
const NETWORK_LIMIT: Duration = Duration::from_secs(120);
/// Where a pull request without a reachable head repository is fetched to.
const PULL_REFS: &str = "refs/saint/pull";

pub(in crate::rpc) async fn prepare(
    state: &AppState,
    payload: &Value,
    scope: Option<&str>,
) -> Result<Value, RpcError> {
    let env = state.gitlab_auth.child_env_for_scope(scope).await;
    prepare_with(state, payload, &env).await
}

pub(super) async fn prepare_with(
    state: &AppState,
    payload: &Value,
    env: &HashMap<String, String>,
) -> Result<Value, RpcError> {
    let field = |name: &str| {
        let value = payload[name].as_str().map(str::trim);
        let value = value.filter(|value| !value.is_empty());
        value.ok_or_else(|| RpcError::new(format!("Missing {name}.")))
    };
    let (cwd, reference) = (field("cwd")?, field("reference")?);
    // `#12` means 12 to `gh`; an option would mean something else.
    let reference = match reference.strip_prefix('#') {
        Some(number) if number.parse::<u64>().is_ok() => number,
        _ if reference.starts_with('-') => {
            return Err(RpcError::new("Invalid pull request reference."))
        }
        _ => reference,
    };
    let git = Git { cwd, env };
    let raw = fetch_gh_pr_view(cwd, Some(reference), env)
        .await
        .map_err(|error| RpcError::exception("Error", error.message))?;
    let _one_at_a_time = lock_repository(&git).await;
    let head = Head::of(&raw)
        .ok_or_else(|| RpcError::new("GitHub did not say which branch the pull request has."))?;
    let worktrees = &state.config.worktrees_dir;
    let local = payload["mode"] == "local";
    let opened = if local {
        open_here(&git, &head, reference).await
    } else {
        open_in_worktree(&git, &head, worktrees).await
    };
    let (branch, worktree) =
        opened.map_err(|failure| RpcError::exception("Error", failure.message))?;
    Ok(json!({
        "pullRequest": map_gh_resolved_pr(&raw),
        "branch": branch,
        "worktreePath": worktree,
    }))
}

/// The branch a pull request asks to merge.
struct Head {
    number: u64,
    branch: String,
    /// `owner/name` of the repository that has the branch.
    repository: Option<String>,
    owner: Option<String>,
    /// The branch the pull request gets here. One from a fork is kept apart, since its name
    /// can be that of any branch of the user.
    local: String,
}

impl Head {
    fn of(raw: &Value) -> Option<Self> {
        let text = |value: &Value| {
            let value = value.as_str().map(str::trim);
            value.filter(|value| !value.is_empty()).map(str::to_owned)
        };
        let number = raw["number"].as_u64()?;
        let branch = text(&raw["headRefName"])?;
        let fork = raw["isCrossRepository"] == true;
        let named = text(&raw["headRepository"]["nameWithOwner"]);
        let owner = text(&raw["headRepositoryOwner"]["login"])
            .or_else(|| Some(named.as_deref()?.split_once('/')?.0.to_owned()));
        // A fork usually has the name of the repository it came from.
        let guessed = || {
            let url = crate::pr_auto_fix::normalize_github_pull_request_url(raw["url"].as_str()?)?;
            let name = text(&raw["headRepository"]["name"]);
            let base = url.strip_prefix("https://github.com/")?.split('/').nth(1);
            let name = name.or_else(|| base.map(str::to_owned))?;
            Some(format!("{}/{name}", owner.as_deref()?))
        };
        let repository = named.or_else(|| if fork { guessed() } else { None });
        let local = if fork {
            format!("saint/pr-{number}/{}", content::branch_fragment(&branch))
        } else {
            branch.clone()
        };
        Some(Self {
            number,
            branch,
            repository,
            owner,
            local,
        })
    }

    /// The remote of the head repository, added when the checkout has none.
    async fn remote(&self, git: &Git<'_>) -> Result<Option<String>, Failure> {
        let Some(repository) = &self.repository else {
            return Ok(None);
        };
        let listed = git.run("ensureRemote.listRemoteUrls", &["remote", "-v"]);
        let remotes: Vec<(String, String)> = listed
            .await?
            .lines()
            .filter_map(|line| {
                let (name, rest) = line.strip_suffix(" (fetch)")?.split_once('\t')?;
                Some((name.to_owned(), rest.to_owned()))
            })
            .collect();
        let known = remotes
            .iter()
            .find(|(_, url)| slug(url).is_some_and(|known| known.eq_ignore_ascii_case(repository)));
        if let Some((name, _)) = known {
            return Ok(Some(name.clone()));
        }
        let args = ["repo", "view", repository, "--json", "url,sshUrl"];
        let viewed = gh(git, &args, GH_LIMIT).await?;
        let viewed: Value = serde_json::from_str(viewed.trim()).unwrap_or_default();
        let origin = git.config("remote.origin.url").await.unwrap_or_default();
        let ssh = origin.starts_with("git@") || origin.starts_with("ssh://");
        let url = viewed[if ssh { "sshUrl" } else { "url" }].as_str();
        let url = url.filter(|url| !url.is_empty()).ok_or_else(|| {
            Failure::manager(OPERATION, "GitHub CLI returned invalid repository JSON.")
        })?;
        let plain = |url: &str| {
            let url = url.trim().trim_end_matches('/').to_lowercase();
            url.strip_suffix(".git").unwrap_or(&url).to_owned()
        };
        if let Some((name, _)) = remotes.iter().find(|(_, known)| plain(known) == plain(url)) {
            return Ok(Some(name.clone()));
        }
        let owner = self.owner.as_deref().unwrap_or("fork");
        let wanted = remote_name(owner);
        let mut name = wanted.clone();
        for suffix in 1.. {
            if !remotes.iter().any(|(known, _)| *known == name) {
                break;
            }
            name = format!("{wanted}-{suffix}");
        }
        git.run("ensureRemote.add", &["remote", "add", &name, url])
            .await?;
        Ok(Some(name))
    }

    /// Lets `branch` pull from and push to the pull request. The checkout works without it.
    async fn track(&self, git: &Git<'_>, branch: &str) {
        let done = match self.remote(git).await {
            Ok(None) => return,
            Ok(Some(remote)) => {
                let upstream = format!("{remote}/{}", self.branch);
                let args = ["branch", "--set-upstream-to", &upstream, branch];
                git.run("setBranchUpstream", &args).await.map(|_| ())
            }
            Err(failure) => Err(failure),
        };
        if let Err(failure) = done {
            tracing::warn!(branch, error = %failure.message, "pull request branch has no upstream");
        }
    }

    /// Fetches the pull request and returns the ref that has it.
    async fn fetch(&self, git: &Git<'_>) -> Result<String, Failure> {
        if let Ok(Some(remote)) = self.remote(git).await {
            let target = format!("refs/remotes/{remote}/{}", self.branch);
            let spec = format!("+refs/heads/{}:{target}", self.branch);
            if fetch(git, &remote, &spec).await.is_ok() {
                return Ok(target);
            }
        }
        // The head repository can be private or deleted; GitHub keeps the commits.
        let remotes = git.ask(&["remote"]).await.unwrap_or_default();
        let remote = remotes.lines().find(|name| *name == "origin");
        let remote = remote.or(remotes.lines().next()).ok_or_else(|| {
            Failure::manager(
                OPERATION,
                "No git remote is configured for this repository.",
            )
        })?;
        let target = format!("{PULL_REFS}/{}", self.number);
        let spec = format!("+refs/pull/{}/head:{target}", self.number);
        fetch(git, remote, &spec).await?;
        Ok(target)
    }

    /// The checkout that has the pull request open already.
    async fn existing(&self, git: &Git<'_>, local: bool) -> Result<Option<Checkout>, Failure> {
        let checkouts = checkouts(git).await?;
        let named = |name: &str| checkouts.iter().find(|open| open.branch == name).cloned();
        if let Some(open) = named(&self.local) {
            return Ok(Some(open));
        }
        let Some(open) = named(&self.branch).filter(|open| !open.here) else {
            return Ok(None);
        };
        // The same name does not make it the same branch.
        let remote = git.config(&format!("branch.{}.remote", open.branch)).await;
        let url = match remote {
            Some(remote) => git.ask(&["remote", "get-url", &remote]).await,
            None => None,
        };
        let other = match (&self.repository, url.as_deref().and_then(slug)) {
            (Some(expected), Some(actual)) => !expected.eq_ignore_ascii_case(&actual),
            _ => false,
        };
        match (other, local) {
            (false, _) => Ok(Some(open)),
            (true, false) => Ok(None),
            (true, true) => Err(Failure::manager(OPERATION, "This branch is checked out in a worktree for a different GitHub repository. Use Worktree to prepare this pull request separately.")),
        }
    }
}

fn slug(url: &str) -> Option<String> {
    let parsed = parse_github_remote(url)?;
    parsed["nameWithOwner"].as_str().map(str::to_owned)
}

fn remote_name(owner: &str) -> String {
    let mut name = String::new();
    for ch in owner.trim().chars() {
        if ch.is_ascii_alphanumeric() || "._-".contains(ch) {
            name.push(ch);
        } else if !name.ends_with('-') {
            name.push('-');
        }
    }
    match name.trim_matches('-') {
        "" => "fork".to_owned(),
        name => name.to_owned(),
    }
}

async fn fetch(git: &Git<'_>, remote: &str, spec: &str) -> Result<(), Failure> {
    let args = ["fetch", "--quiet", "--no-tags", remote, spec];
    match tokio::time::timeout(NETWORK_LIMIT, git.run("fetchPullRequestBranch", &args)).await {
        Ok(done) => done.map(|_| ()),
        Err(_) => Err(git.failure("fetchPullRequestBranch", &args, "git fetch timed out")),
    }
}

#[derive(Clone)]
struct Checkout {
    path: String,
    branch: String,
    /// It is the folder the user opened the pull request from.
    here: bool,
}

fn canonical(path: &str) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.into())
}

/// Every branch that is checked out somewhere.
async fn checkouts(git: &Git<'_>) -> Result<Vec<Checkout>, Failure> {
    let args = ["worktree", "list", "--porcelain"];
    let listed = git.run("listBranches", &args).await?;
    let top = git.ask(&["rev-parse", "--show-toplevel"]).await;
    let here = canonical(top.as_deref().unwrap_or(git.cwd));
    let mut open = Vec::new();
    let mut path = "";
    for line in listed.lines() {
        if let Some(found) = line.strip_prefix("worktree ") {
            path = found;
        } else if let Some(branch) = line.strip_prefix("branch refs/heads/") {
            if Path::new(path).exists() {
                open.push(Checkout {
                    path: path.to_owned(),
                    branch: branch.to_owned(),
                    here: canonical(path) == here,
                });
            }
        }
    }
    Ok(open)
}

/// Whether the branch has commits no remote is known to have.
async fn has_own_commits(git: &Git<'_>, branch: &str) -> bool {
    let branch = format!("refs/heads/{branch}");
    if !git.commit_exists(&branch).await {
        return false;
    }
    let pulls = format!("--glob={PULL_REFS}/*");
    let args = [
        "rev-list",
        "--max-count=1",
        &branch,
        "--not",
        "--remotes",
        &pulls,
    ];
    // Unknown counts as yes: then nothing is overwritten.
    match git.run("hasOwnCommits", &args).await {
        Ok(found) => !found.trim().is_empty(),
        Err(_) => true,
    }
}

type Opened = Result<(String, Option<String>), Failure>;

async fn open_here(git: &Git<'_>, head: &Head, reference: &str) -> Opened {
    if let Some(open) = head.existing(git, true).await?.filter(|open| !open.here) {
        return reuse(git, head, open).await;
    }
    let mut args = vec!["pr", "checkout", reference];
    // Forcing would drop commits that exist only here; without it `gh` refuses instead.
    if !has_own_commits(git, &head.branch).await {
        args.push("--force");
    }
    gh(git, &args, NETWORK_LIMIT).await?;
    let branch = git.ask(&["branch", "--show-current"]).await;
    let branch = branch.unwrap_or_else(|| head.branch.clone());
    head.track(git, &branch).await;
    Ok((branch, None))
}

async fn reuse(git: &Git<'_>, head: &Head, open: Checkout) -> Opened {
    let there = Git {
        cwd: &open.path,
        env: git.env,
    };
    head.track(&there, &open.branch).await;
    Ok((open.branch, Some(open.path)))
}

async fn open_in_worktree(git: &Git<'_>, head: &Head, worktrees: &Path) -> Opened {
    if let Some(open) = head.existing(git, false).await? {
        if open.here {
            return Err(Failure::manager(OPERATION, "This PR branch is already checked out in the main repo. Use Local, or switch the main repo off that branch before creating a worktree thread."));
        }
        return reuse(git, head, open).await;
    }
    let branch = &head.local;
    let own_commits = has_own_commits(git, branch).await;
    let fetched = head.fetch(git).await?;
    let here = format!("refs/heads/{branch}");
    let ahead = ["merge-base", "--is-ancestor", &fetched, &here];
    if !own_commits {
        let args = ["branch", "--force", "--no-track", branch, &fetched];
        git.run("fetchRemoteBranch.materialize", &args).await?;
    } else if git.run("isAncestor", &ahead).await.is_err() {
        let detail = format!("The local branch {branch} has commits that are not in this pull request. Push or rename that branch first.");
        return Err(Failure::manager(OPERATION, &detail));
    }
    let path = default_worktree_path(worktrees, Path::new(git.cwd), branch);
    let _ = std::fs::create_dir_all(worktrees);
    let args = ["worktree", "add", &path, branch];
    git.run("createWorktree", &args).await?;
    let there = Git {
        cwd: &path,
        env: git.env,
    };
    head.track(&there, branch).await;
    Ok((branch.clone(), Some(path)))
}
