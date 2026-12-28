//! Finds or opens the pull request of a pushed branch.
use super::{
    content::{self, Range, Writing},
    git::Git,
    Failure, Run,
};
use crate::rpc::{projects_and_git::no_window_cmd, Scratch};
use serde_json::{json, Value};
use std::time::Duration;

const GH_LIMIT: Duration = Duration::from_secs(30);
const TEMPLATE_BYTES: usize = 8_000;
const MAX_TEMPLATES: usize = 16;

/// Runs `gh` in the checkout.
pub(super) async fn gh(git: &Git<'_>, args: &[&str], limit: Duration) -> Result<String, Failure> {
    let failed = |detail: String| Failure {
        message: format!("GitHub CLI failed in execute: {detail}"),
        error: json!({"_tag":"GitHubCliError","operation":"execute","detail":detail}),
    };
    let mut command = no_window_cmd("gh");
    command
        .args(args)
        .current_dir(git.cwd)
        .envs(git.env)
        .kill_on_drop(true);
    let output = match tokio::time::timeout(limit, command.output()).await {
        Err(_) => return Err(failed("GitHub CLI command timed out.".into())),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(failed(
                "GitHub CLI (`gh`) is required but not available on PATH.".into(),
            ))
        }
        Ok(Err(error)) => return Err(failed(error.to_string())),
        Ok(Ok(output)) => output,
    };
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(failed(
        match String::from_utf8_lossy(&output.stderr).trim() {
            "" => "GitHub CLI command failed.".to_owned(),
            detail => detail.to_owned(),
        },
    ))
}

/// Where the branch's commits live on GitHub.
struct Head {
    branch: String,
    /// `owner/name`, lowercase, of the remote the branch is pushed to.
    repository: Option<String>,
    remote: Option<String>,
    /// The branch is in a fork of the repository the pull request goes to.
    fork: bool,
}

async fn repository(git: &Git<'_>, remote: &str) -> Option<String> {
    let url = git.ask(&["remote", "get-url", remote]).await?;
    let parsed = crate::rpc::projects_and_git::parse_github_remote(&url)?;
    parsed["nameWithOwner"].as_str().map(str::to_lowercase)
}

impl Head {
    async fn of(git: &Git<'_>, branch: &str, upstream: &str) -> Self {
        let remote = git.config(&format!("branch.{branch}.remote")).await;
        let tracked = match &remote {
            Some(remote) => upstream.strip_prefix(&format!("{remote}/")),
            None => upstream.split_once('/').map(|(_, branch)| branch),
        };
        let repository = match &remote {
            Some(remote) => repository(git, remote).await,
            None => None,
        };
        let origin = self::repository(git, "origin").await;
        let fork = match (&repository, &origin) {
            (Some(repository), Some(origin)) => repository != origin,
            (Some(_), None) => remote.as_deref() != Some("origin"),
            _ => false,
        };
        let branch = tracked
            .filter(|name| !name.is_empty())
            .unwrap_or(branch)
            .to_owned();
        Self {
            branch,
            repository,
            remote,
            fork,
        }
    }

    fn owns(&self, pull_request: &Value) -> bool {
        let fork = pull_request["isCrossRepository"].as_bool();
        if pull_request["headRefName"] != self.branch.as_str()
            || fork.is_some_and(|fork| fork != self.fork)
        {
            return false;
        }
        let Some((owner, name)) = self
            .repository
            .as_deref()
            .and_then(|slug| slug.split_once('/'))
        else {
            return true;
        };
        let reported = |value: &Value| {
            value
                .as_str()
                .map(str::to_lowercase)
                .filter(|text| !text.is_empty())
        };
        let same = |found: Option<String>, expected: &str| found.map(|found| found == expected);
        let same_owner = same(
            reported(&pull_request["headRepositoryOwner"]["login"]),
            owner,
        );
        let same_name = same(reported(&pull_request["headRepository"]["name"]), name);
        // A fork that no longer says whose it is could be anyone's branch of that name.
        same_owner.unwrap_or(!self.fork) && same_name.unwrap_or(true)
    }

    async fn open_pull_request(&self, git: &Git<'_>) -> Result<Option<Value>, Failure> {
        let fields = "number,title,url,baseRefName,headRefName,isCrossRepository,headRepository,headRepositoryOwner";
        let args = [
            "pr",
            "list",
            "--head",
            &self.branch,
            "--state",
            "open",
            "--limit",
            "10",
            "--json",
            fields,
        ];
        let listed = gh(git, &args, GH_LIMIT).await?;
        let found: Vec<Value> = serde_json::from_str(listed.trim()).map_err(|_| {
            Failure::manager("runPrStep", "GitHub CLI returned invalid PR list JSON.")
        })?;
        Ok(found
            .into_iter()
            .find(|pull_request| self.owns(pull_request)))
    }
}

fn step(status: &str, pull_request: &Value) -> Value {
    json!({
        "status": status,
        "url": pull_request["url"], "number": pull_request["number"], "title": pull_request["title"],
        "baseBranch": pull_request["baseRefName"], "headBranch": pull_request["headRefName"],
    })
}

async fn base_branch(git: &Git<'_>, branch: &str, head: &Head) -> String {
    if let Some(configured) = git.config(&format!("branch.{branch}.gh-merge-base")).await {
        return configured;
    }
    if !head.fork && head.branch != branch {
        return head.branch.clone();
    }
    let args = [
        "repo",
        "view",
        "--json",
        "defaultBranchRef",
        "--jq",
        ".defaultBranchRef.name",
    ];
    let default = gh(git, &args, GH_LIMIT).await.unwrap_or_default();
    match default.trim() {
        "" => "main".to_owned(),
        default => default.to_owned(),
    }
}

/// The newest ref of `branch`: its upstream when the local copy is only behind, and the
/// remote's copy when there is no local one.
pub(super) async fn newest_ref(git: &Git<'_>, branch: &str, remote: &str) -> Option<String> {
    let local = format!("refs/heads/{branch}");
    let args = [
        "for-each-ref",
        "--format=%(refname)%09%(upstream)%09%(upstream:track,nobracket)",
        &local,
    ];
    let tracking = git.ask(&args).await.unwrap_or_default();
    let mut fields = tracking.lines().next().unwrap_or_default().split('\t');
    if fields.next() == Some(local.as_str()) {
        let upstream = fields
            .next()
            .and_then(|name| name.strip_prefix("refs/remotes/"));
        let behind = fields
            .next()
            .is_some_and(|track| track.starts_with("behind "));
        return Some(match upstream {
            Some(upstream) if behind => upstream.to_owned(),
            _ => branch.to_owned(),
        });
    }
    let remote = format!("{remote}/{branch}");
    git.commit_exists(&format!("refs/remotes/{remote}"))
        .await
        .then_some(remote)
}

async fn range(git: &Git<'_>, base: &str) -> Result<Range, Failure> {
    let base = newest_ref(git, base, "origin")
        .await
        .unwrap_or_else(|| base.to_owned());
    // The base can hold commits newer than this branch; they are not part of its changes.
    let from = git
        .ask(&["merge-base", &base, "HEAD"])
        .await
        .unwrap_or_else(|| base.clone());
    let (log, changes) = (format!("{base}..HEAD"), format!("{from}..HEAD"));
    let patch = [
        "diff",
        "--patch",
        "--minimal",
        "--no-ext-diff",
        "--no-textconv",
        &changes,
    ];
    let (log, stat) = (["log", "--no-show-signature", "--oneline", &log], ["diff", "--stat", &changes]);
    let (commits, stat, patch) = tokio::try_join!(
        git.run("readRangeContext.log", &log),
        git.run("readRangeContext.diffStat", &stat),
        git.read("readRangeContext.diffPatch", &patch, 1024 * 1024),
    )?;
    Ok(Range {
        commits,
        stat,
        patch,
    })
}

struct Entry {
    mode: String,
    id: String,
    name: String,
}

async fn tree(git: &Git<'_>, id: &str) -> Vec<Entry> {
    let listed = git.ask(&["ls-tree", "-z", id]).await.unwrap_or_default();
    let entry = |record: &str| {
        let (about, name) = record.split_once('\t')?;
        let mut about = about.split(' ');
        let (mode, _, id) = (about.next()?, about.next()?, about.next()?);
        Some(Entry {
            mode: mode.to_owned(),
            id: id.to_owned(),
            name: name.to_owned(),
        })
    };
    listed.split('\0').filter_map(entry).collect()
}

async fn folder(git: &Git<'_>, entries: &[Entry], name: &str) -> Vec<Entry> {
    match entries
        .iter()
        .find(|entry| entry.mode == "040000" && entry.name == name)
    {
        Some(found) => tree(git, &found.id).await,
        None => Vec::new(),
    }
}

/// The only template among `entries`; `Err` when there are several to choose from.
async fn single_template(
    git: &Git<'_>,
    entries: &[Entry],
    named: impl Fn(&str) -> bool,
) -> Result<Option<String>, ()> {
    let wanted: Vec<&Entry> = entries
        .iter()
        .filter(|entry| {
            matches!(entry.mode.as_str(), "100644" | "100755") && named(&entry.name.to_lowercase())
        })
        .collect();
    if wanted.len() > MAX_TEMPLATES {
        return Err(());
    }
    let mut found = None;
    for entry in wanted {
        let args = ["cat-file", "blob", &entry.id];
        let Ok(text) = git.read("readTemplate", &args, 100_000).await else {
            continue;
        };
        if text.trim().is_empty() || text.contains('\0') {
            continue;
        }
        let text = if text.len() > TEMPLATE_BYTES {
            let end = (0..=TEMPLATE_BYTES)
                .rev()
                .find(|end| text.is_char_boundary(*end));
            format!("{}\n\n[truncated]", text[..end.unwrap_or(0)].trim_end())
        } else {
            text.trim().to_owned()
        };
        if found.replace(text).is_some() {
            return Err(());
        }
    }
    Ok(found)
}

/// The repository's pull request template as committed in `reference`. Only git objects are
/// read, so a link in the repository cannot point at a file elsewhere on this machine.
async fn template(git: &Git<'_>, reference: &str) -> Option<String> {
    let id = format!("{reference}^{{tree}}");
    let id = git
        .ask(&["rev-parse", "--verify", "--end-of-options", &id])
        .await?;
    let root = tree(git, &id).await;
    let places = [
        folder(git, &root, ".github").await,
        folder(git, &root, "docs").await,
    ];
    let [github, docs] = &places;
    let single = |name: &str| {
        matches!(
            name,
            "pull_request_template.md" | "pull_request_template.txt"
        )
    };
    for entries in [github, &root, docs] {
        if let Some(found) = single_template(git, entries, single).await.ok()? {
            return Some(found);
        }
    }
    let mut choices = Vec::new();
    for entries in [github, &root, docs] {
        choices.extend(folder(git, entries, "PULL_REQUEST_TEMPLATE").await);
    }
    let any = |name: &str| name.ends_with(".md") || name.ends_with(".txt");
    single_template(git, &choices, any).await.ok()?
}

impl Run<'_> {
    pub(super) async fn pull_request(&self, writing: &Writing) -> Result<Value, Failure> {
        let git = &self.git;
        let fail = |detail: &str| Failure::manager("runPrStep", detail);
        let status = super::status(git).await?;
        let Some(branch) = status.branch else {
            return Err(fail("Cannot create a pull request from detached HEAD."));
        };
        let Some(upstream) = status.upstream else {
            return Err(fail(
                "Current branch has not been pushed. Push before creating a PR.",
            ));
        };
        let head = Head::of(git, &branch, &upstream).await;
        if let Some(open) = head.open_pull_request(git).await? {
            return Ok(step("opened_existing", &open));
        }
        let base = base_branch(git, &branch, &head).await;
        if !head.fork && base == head.branch {
            return Err(fail(&format!(
                "Cannot create a pull request from '{base}' into itself. Create or switch to a feature branch and retry."
            )));
        }
        let given = |key: &str| {
            self.payload[key]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
        };
        let (title, body) = match (given("prTitle"), given("prBody")) {
            (Some(title), Some(body)) => (title.to_owned(), body.to_owned()),
            (title, body) => {
                let remote = head
                    .remote
                    .as_deref()
                    .filter(|_| !head.fork)
                    .unwrap_or("origin");
                let published = format!("refs/remotes/{remote}/{base}");
                let reference = if git.commit_exists(&published).await {
                    &published
                } else {
                    &base
                };
                let template = template(git, reference).await;
                let range = range(git, &base).await?;
                let prompt = content::pull_request_prompt(
                    writing,
                    &base,
                    &head.branch,
                    &range,
                    template.as_deref(),
                );
                let made = self
                    .write("generatePrContent", "pullRequest", &prompt)
                    .await?;
                let made = |key: &str| made[key].as_str().unwrap_or_default().trim().to_owned();
                let line = made("title")
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                let line = if line.is_empty() {
                    "Update project changes".to_owned()
                } else {
                    line
                };
                (
                    title.map_or(line, str::to_owned),
                    body.map_or_else(|| made("body"), str::to_owned),
                )
            }
        };
        let scratch = Scratch::create("pr-body").map_err(|error| fail(&error.to_string()))?;
        let file = scratch.0.join("body.md");
        std::fs::write(&file, body).map_err(|error| fail(&error.to_string()))?;
        let owner = head
            .repository
            .as_deref()
            .and_then(|slug| slug.split_once('/'));
        let selector = match owner.filter(|_| head.fork) {
            Some((owner, _)) => format!("{owner}:{}", head.branch),
            None => head.branch.clone(),
        };
        let file = file.to_string_lossy();
        let mut args = vec![
            "pr",
            "create",
            "--base",
            &base,
            "--head",
            &selector,
            "--title",
            &title,
            "--body-file",
            &file,
        ];
        if self.payload["prDraft"] == true {
            args.push("--draft");
        }
        if let Err(error) = gh(git, &args, 2 * GH_LIMIT).await {
            // Someone else may have opened it since the check above.
            let raced = error.message.to_lowercase().contains("already exists");
            let open = if raced {
                head.open_pull_request(git).await?
            } else {
                None
            };
            return open.map(|open| step("opened_existing", &open)).ok_or(error);
        }
        Ok(match head.open_pull_request(git).await? {
            Some(open) => step("created", &open),
            None => {
                json!({"status":"created","baseBranch":base,"headBranch":head.branch,"title":title})
            }
        })
    }
}
