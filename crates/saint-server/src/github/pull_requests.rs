//! Detail, diff, actions and comments of one pull request
//! (TypeScript `pullRequestOperations.ts`).
use super::{
    cli::{git, parse, Call, Done, GhError, HOST},
    field,
    shape::{
        avatar_url, list, mergeability, nodes, positive, pull_request_detail, pull_state,
        sort_by_creation, text,
    },
    Failure, GitHub, Target,
};
use crate::AppState;
use serde_json::{json, Value};
use std::{collections::HashSet, time::Duration};

const DETAIL_FIELDS: &str = "number,title,body,url,author,state,isDraft,mergeable,mergeStateStatus,additions,deletions,changedFiles,headRefName,baseRefName,reviewDecision,reviewRequests,reviews,comments,statusCheckRollup,commits,labels,maintainerCanModify,createdAt,updatedAt,mergedAt,closedAt";
const THREAD_PAGES: usize = 5;
const MAX_REVIEW_COMMENTS: usize = 20;
const MERGE_POLLS: usize = 300;

// Resolved threads are left out afterwards: the connection cannot filter them.
const THREADS_QUERY: &str =
    "query($owner: String!, $repo: String!, $number: Int!, $first: Int!, $after: String) {
  repository(owner: $owner, name: $repo) {
    pullRequest(number: $number) {
      reviewThreads(first: $first, after: $after) {
        nodes {
          isResolved
          comments(first: 1) {
            nodes {
              id
              body
              path
              url
              createdAt
              author { login }
            }
          }
        }
        pageInfo {
          hasNextPage
          endCursor
        }
      }
    }
  }
}";

const STACK_QUERY: &str =
    "query($owner: String!, $repo: String!, $number: Int!, $first: Int!, $after: String) {
  repository(owner: $owner, name: $repo) {
    pullRequest(number: $number) {
      stackEntry { position }
      stack {
        number
        size
        baseRefName
        entries(first: $first, after: $after) {
          totalCount
          nodes {
            position
            pullRequest {
              number
              title
              url
              headRefName
              baseRefName
              state
              isDraft
              mergedAt
              mergeable
              mergeStateStatus
            }
          }
          pageInfo {
            hasNextPage
            endCursor
          }
        }
      }
    }
  }
}";

/// Comments of unresolved review threads.
#[derive(Default)]
pub(crate) struct ReviewComments {
    pub comments: Vec<Value>,
    pub truncated: bool,
}

/// A comment whose body, path and author are read from the first comment of its thread.
fn thread_comment(thread: &Value) -> Option<Value> {
    if thread["isResolved"] == true {
        return None;
    }
    let root = nodes(&thread["comments"]).iter().find(|it| !it.is_null())?;
    Some(json!({
        "id": text(&root["id"])?,
        "author": text(&root["author"]["login"]),
        "body": root["body"].as_str().unwrap_or(""),
        "path": text(&root["path"]),
        "url": root["url"].as_str(),
        "createdAt": text(&root["createdAt"]),
    }))
}

/// The next page's cursor. `Err` when GitHub says there is one and does not name it.
fn next_page(connection: &Value) -> Result<Option<&str>, ()> {
    let page = &connection["pageInfo"];
    match (page["hasNextPage"] == true, text(&page["endCursor"])) {
        (false, _) => Ok(None),
        (true, None) => Err(()),
        (true, cursor) => Ok(cursor),
    }
}

/// The unresolved review comments of a pull request, for a caller without a [`Target`].
pub(crate) async fn review_comments(
    state: &AppState,
    cwd: &str,
    repository: &str,
    number: i64,
) -> Result<ReviewComments, String> {
    let github = &state.github;
    let read = github.review_comments(cwd, repository, number);
    read.await.map_err(|error| error.message())
}

fn split_metadata(answer: &str) -> Option<(&str, &str, &str)> {
    let mut words = answer.split_whitespace();
    Some((words.next()?, words.next()?, words.next()?))
}

impl GitHub {
    /// One page of a connection of the pull request.
    async fn page(
        &self,
        operation: &'static str,
        invalid: &str,
        cwd: &str,
        query: &str,
        (repository, number, first): (&str, i64, usize),
        after: Option<&str>,
    ) -> Result<Value, GhError> {
        let (owner, repo) = repository.split_once('/').unwrap_or_default();
        let mut vars = vec![
            format!("owner={owner}"),
            format!("repo={repo}"),
            format!("number={number}"),
            format!("first={first}"),
        ];
        vars.extend(after.map(|after| format!("after={after}")));
        let vars: Vec<&str> = vars.iter().flat_map(|it| ["-F", it.as_str()]).collect();
        let done = self.cli.graphql(cwd, query, &vars, false).await?;
        let answer = parse(operation, invalid, &done.stdout)?;
        let errors: Vec<&Value> = list(&answer["errors"])
            .iter()
            .filter(|error| text(&error["message"]).is_some())
            .collect();
        match GhError::of_graphql(operation, &errors) {
            Some(error) => Err(error),
            None => Ok(answer["data"]["repository"]["pullRequest"].clone()),
        }
    }

    async fn review_comments(
        &self,
        cwd: &str,
        repository: &str,
        number: i64,
    ) -> Result<ReviewComments, GhError> {
        let mut found = ReviewComments::default();
        let mut after: Option<String> = None;
        for page in 1.. {
            let answer = self
                .page(
                    "getPullRequestReviewComments",
                    "GitHub CLI returned invalid review threads JSON.",
                    cwd,
                    THREADS_QUERY,
                    (repository, number, 50),
                    after.as_deref(),
                )
                .await?;
            let threads = &answer["reviewThreads"];
            for comment in nodes(threads).iter().filter_map(thread_comment) {
                match found.comments.len() < MAX_REVIEW_COMMENTS {
                    true => found.comments.push(comment),
                    false => found.truncated = true,
                }
            }
            let next = next_page(threads);
            let full = page >= THREAD_PAGES || found.comments.len() >= MAX_REVIEW_COMMENTS;
            match next {
                Ok(None) => break,
                Ok(Some(cursor)) if !full => after = Some(cursor.to_owned()),
                // More threads remain than are read, or than can be paged to.
                _ => {
                    found.truncated = true;
                    break;
                }
            }
        }
        Ok(found)
    }

    /// The stack a pull request is part of, whole and in order, or null.
    async fn stack(&self, target: &Target) -> Result<Value, GhError> {
        const OPERATION: &str = "getPullRequestStack";
        let wrong = |detail: &str| GhError::other(OPERATION, detail);
        let mut entries = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut after: Option<String> = None;
        let mut first: Option<Value> = None;
        loop {
            let page = self
                .page(
                    OPERATION,
                    "GitHub CLI returned invalid pull request stack JSON.",
                    &target.project.root,
                    STACK_QUERY,
                    (&target.repository, target.number, 100),
                    after.as_deref(),
                )
                .await?;
            let connection = &page["stack"]["entries"];
            entries.extend(nodes(connection).iter().filter_map(stack_entry));
            let next = next_page(connection).map(|next| next.map(str::to_owned));
            first.get_or_insert(page);
            match next {
                Ok(None) => break,
                Ok(Some(cursor)) if seen.insert(cursor.clone()) => after = Some(cursor),
                _ => {
                    return Err(wrong(
                        "GitHub returned invalid pull request stack pagination metadata.",
                    ))
                }
            }
        }
        let page = first.unwrap_or_default();
        let (stack, selected) = (&page["stack"], &page["stackEntry"]);
        if stack.is_null() && selected.is_null() {
            return Ok(Value::Null);
        }
        let position = positive(&selected["position"]);
        let (Some(number), Some(size), Some(base), Some(position)) = (
            positive(&stack["number"]),
            positive(&stack["size"]),
            text(&stack["baseRefName"]),
            position,
        ) else {
            return Err(wrong(
                "GitHub returned incomplete pull request stack metadata.",
            ));
        };
        entries.sort_by_key(|entry| entry["position"].as_i64());
        let ordered = entries
            .iter()
            .zip(1..)
            .all(|(entry, position)| entry["position"] == position);
        let own = usize::try_from(position - 1).ok();
        let own = own.and_then(|index| entries.get(index));
        if stack["entries"]["totalCount"] != size
            || entries.len() as i64 != size
            || !ordered
            || !own.is_some_and(|entry| entry["number"] == target.number)
        {
            return Err(wrong(
                "GitHub returned a partial or inconsistent pull request stack.",
            ));
        }
        Ok(json!({
            "number": number,
            "size": size,
            "position": position,
            "baseBranch": base,
            "entries": entries,
        }))
    }

    /// The ways this repository allows a pull request to be merged.
    async fn read_merge_methods(&self, target: &Target) -> Result<Value, GhError> {
        const OPERATION: &str = "getRepositoryMergeCapabilities";
        const INVALID: &str = "GitHub CLI returned invalid repository merge settings JSON.";
        let repository = format!("{HOST}/{}", target.repository);
        let args = [
            "repo",
            "view",
            &repository,
            "--json",
            "mergeCommitAllowed,squashMergeAllowed,rebaseMergeAllowed,deleteBranchOnMerge",
        ];
        let done = self.gh(target, &args).await?;
        let raw = parse(OPERATION, INVALID, &done.stdout)?;
        let allowed = |key: &str| {
            let answer = raw[key].as_bool();
            answer.ok_or_else(|| GhError::other(OPERATION, INVALID))
        };
        Ok(json!({
            "merge": allowed("mergeCommitAllowed")?,
            "squash": allowed("squashMergeAllowed")?,
            "rebase": allowed("rebaseMergeAllowed")?,
            "deleteBranchOnMerge": allowed("deleteBranchOnMerge")?,
        }))
    }

    async fn gh(&self, target: &Target, args: &[&str]) -> Result<Done, GhError> {
        let call = Call {
            cwd: &target.project.root,
            args,
            ..Default::default()
        };
        self.cli.run(call).await
    }

    async fn read_detail(&self, target: &Target) -> Result<Value, GhError> {
        const OPERATION: &str = "getPullRequestDetail";
        const INVALID: &str = "GitHub CLI returned invalid pull request detail JSON.";
        let (number, repository) = (
            target.number.to_string(),
            format!("{HOST}/{}", target.repository),
        );
        let args = [
            "pr",
            "view",
            &number,
            "--repo",
            &repository,
            "--json",
            DETAIL_FIELDS,
        ];
        let done = self.gh(target, &args).await?;
        let raw = parse(OPERATION, INVALID, &done.stdout)?;
        pull_request_detail(&raw).ok_or_else(|| GhError::other(OPERATION, INVALID))
    }

    async fn load_detail(&self, target: &Target) -> Result<Value, GhError> {
        let methods = self.cli.read(self.read_merge_methods(target));
        let repository = target.repository.to_lowercase();
        // The panel still opens without the review threads or the stack, and says so.
        let threads = async {
            let read =
                self.review_comments(&target.project.root, &target.repository, target.number);
            Ok(self.cli.read(read).await.ok())
        };
        let stack = async { Ok(self.cli.read(self.stack(target)).await.ok()) };
        let (mut detail, methods, threads, stack) = tokio::try_join!(
            Box::pin(self.cli.read(self.read_detail(target))),
            Box::pin(self.merge_methods.get(&repository, methods)),
            Box::pin(threads),
            Box::pin(stack)
        )?;
        let incomplete = threads.is_none();
        let threads = threads.unwrap_or_default();
        let mut comments = detail["comments"].take();
        if let Some(comments) = comments.as_array_mut() {
            comments.extend(threads.comments.iter().map(|comment| {
                let author = comment["author"].as_str().map(|login| {
                    json!({"login": login, "name": null, "avatarUrl": avatar_url(login), "url": null})
                });
                let at = &comment["createdAt"];
                json!({
                    "id": comment["id"],
                    "kind": "review-comment",
                    "author": author,
                    "body": comment["body"],
                    "createdAt": if at.is_null() { &detail["updatedAt"] } else { at },
                    "updatedAt": null,
                    "url": comment["url"],
                    "path": comment["path"],
                    "reviewState": null,
                })
            }));
            sort_by_creation(comments);
        }
        detail["comments"] = comments;
        detail["commentsTruncated"] = threads.truncated.into();
        detail["commentsIncomplete"] = incomplete.into();
        detail["mergeCapabilities"] = methods;
        detail["stackMetadataIncomplete"] = stack.is_none().into();
        detail["stack"] = stack.unwrap_or_default();
        detail["projectId"] = target.project.id.clone().into();
        detail["projectTitle"] = target.project.title.clone().into();
        detail["workspaceRoot"] = target.project.root.clone().into();
        detail["repository"] = target.repository.clone().into();
        Ok(detail)
    }

    pub async fn detail(&self, state: &AppState, payload: &Value) -> Result<Value, Failure> {
        let target = self.target(state, payload, false).await?;
        let key = format!("{}\0{}", target.key(), target.project.id);
        if payload["forceRefresh"] == true {
            self.pull_requests.invalidate(&key);
        }
        let load = Box::pin(self.load_detail(&target));
        Ok(self.pull_requests.get(&key, load).await?)
    }

    pub async fn diff(&self, state: &AppState, payload: &Value) -> Result<Value, Failure> {
        let target = self.target(state, payload, false).await?;
        let done = self.cli.read(self.read_diff(&target)).await?;
        Ok(json!({ "patch": done.stdout, "truncated": done.truncated }))
    }

    async fn read_diff(&self, target: &Target) -> Result<Done, GhError> {
        let (number, repository) = (
            target.number.to_string(),
            format!("{HOST}/{}", target.repository),
        );
        let args = [
            "pr",
            "diff",
            &number,
            "--repo",
            &repository,
            "--color",
            "never",
            "--patch",
        ];
        let call = Call {
            cwd: &target.project.root,
            args: &args,
            truncate: true,
            ..Default::default()
        };
        match self.cli.run(call).await {
            // GitHub refuses the diff of more than 300 files; the checkout can make it.
            Err(error) if refuses_size(&error.detail) => Box::pin(self.local_diff(target)).await,
            done => done,
        }
    }

    /// `git diff base...head`, which is what GitHub shows. The commits are fetched only when
    /// the checkout does not have them.
    async fn local_diff(&self, target: &Target) -> Result<Done, GhError> {
        let cwd = target.project.root.as_str();
        let path = format!("repos/{}/pulls/{}", target.repository, target.number);
        let args = [
            "api",
            "--hostname",
            HOST,
            &path,
            "--jq",
            r#"[.base.ref, .base.sha, .head.sha] | join(" ")"#,
        ];
        let answer = self.gh(target, &args).await?.stdout;
        let Some((base, base_sha, head_sha)) = split_metadata(&answer) else {
            return Err(GhError::other(
                "getPullRequestDiff",
                "Could not resolve the pull request's base and head commits.",
            ));
        };
        let range = format!("{base_sha}...{head_sha}");
        let args = [
            "diff",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &range,
        ];
        let diff = || {
            git(Call {
                cwd,
                args: &args,
                truncate: true,
                ..Default::default()
            })
        };
        let mut done = diff().await;
        if !matches!(&done, Err(error) if misses_commits(&error.detail)) {
            return done;
        }
        let shallow = git(Call {
            cwd,
            args: &["rev-parse", "--is-shallow-repository"],
            ..Default::default()
        });
        let shallow = shallow.await?.stdout.trim() == "true";
        let source = fetch_source(cwd, &target.repository).await;
        let head = format!("refs/pull/{}/head", target.number);
        // A shallow checkout is deepened step by step instead of becoming a full clone.
        let steps: &[Option<u32>] = match shallow {
            true => &[Some(64), Some(256), Some(1024)],
            false => &[None],
        };
        for step in steps {
            let deepen = step.map(|commits| format!("--deepen={commits}"));
            let mut fetch = vec!["fetch", "--quiet"];
            fetch.extend(deepen.as_deref());
            fetch.extend(["--", &source, &head, base]);
            git(Call {
                cwd,
                args: &fetch,
                limit: Some(Duration::from_secs(120)),
                ..Default::default()
            })
            .await?;
            done = diff().await;
            let deeper = |error: &GhError| error.detail.to_lowercase().contains("no merge base");
            if !matches!(&done, Err(error) if deeper(error)) {
                break;
            }
        }
        done
    }

    pub async fn action(&self, state: &AppState, payload: &Value) -> Result<Value, Failure> {
        let target = self.target(state, payload, false).await?;
        let action = field(payload, "action")?;
        let method = match &payload["mergeMethod"] {
            Value::Null => "merge",
            method => match method.as_str() {
                Some(method @ ("merge" | "squash" | "rebase")) => method,
                _ => return Err(Failure::Other("Unsupported merge method.".into())),
            },
        };
        let (number, repository) = (
            target.number.to_string(),
            format!("{HOST}/{}", target.repository),
        );
        let mut args = match action {
            "merge" => {
                // Read anew: these answers allow the merge.
                let allowed = self.read_merge_methods(&target).await?;
                if allowed[method] != true {
                    return Err(Failure::Other(format!(
                        "The repository does not allow the {method} merge method."
                    )));
                }
                Box::pin(self.stack(&target)).await?;
                vec![]
            }
            "ready" | "draft" => vec!["pr", "ready"],
            "close" | "reopen" => vec!["pr", action],
            other => {
                return Err(Failure::Other(format!(
                    "Unsupported pull request action: {other}"
                )))
            }
        };
        let done = if action == "merge" {
            Box::pin(self.merge(&target, method)).await.map(Some)
        } else {
            args.extend([&*number, "--repo", &repository]);
            args.extend((action == "draft").then_some("--undo"));
            self.gh(&target, &args).await.map(|_| None)
        };
        // Also after a failure: GitHub may have done it before the answer was lost.
        self.changed(&target, action == "merge");
        let mut result = target.result();
        result["mergeOutcome"] = done?.into();
        result["workspaceRoot"] = target.project.root.into();
        Ok(result)
    }

    /// Merges through GitHub's asynchronous API, which also merges a stack or joins a merge
    /// queue, and where a repository does not have it with `gh pr merge`.
    async fn merge(&self, target: &Target, method: &str) -> Result<&'static str, GhError> {
        const OPERATION: &str = "runPullRequestAction";
        let endpoint = format!(
            "repos/{}/pulls/{}/merge-async",
            target.repository, target.number
        );
        let body = json!({"merge_method": method, "merge_action": "default"}).to_string();
        let args = [
            "api",
            "--hostname",
            HOST,
            "--method",
            "PUT",
            &endpoint,
            "--input",
            "-",
        ];
        let submitted = self
            .cli
            .run(Call {
                cwd: &target.project.root,
                args: &args,
                stdin: Some(&body),
                // A merge already under way is a 409 with its id, a closed pull request a 400
                // with the reason: both answers are useful.
                allow_failure: true,
                ..Default::default()
            })
            .await?;
        let said = format!("{}\n{}", submitted.stdout, submitted.stderr).to_lowercase();
        if !submitted.ok && (said.contains("http 404") || said.contains("not found")) {
            let (number, repository) = (
                target.number.to_string(),
                format!("{HOST}/{}", target.repository),
            );
            let flag = format!("--{method}");
            let args = ["pr", "merge", &number, "--repo", &repository, &flag];
            self.gh(target, &args).await?;
            return Ok("merged");
        }
        let mut answer = merge_answer(&submitted)?;
        for _ in 0..MERGE_POLLS {
            match answer["status"].as_str() {
                Some("merged") => return Ok("merged"),
                Some("enqueued") => return Ok("enqueued"),
                Some("failed") => {
                    let said = text(&answer["details"]["message"]);
                    return Err(GhError::other(
                        OPERATION,
                        said.unwrap_or("GitHub could not merge the pull request."),
                    ));
                }
                Some("pending") => {}
                _ => {
                    return Err(GhError::other(
                        OPERATION,
                        "GitHub returned an invalid asynchronous merge response.",
                    ))
                }
            }
            let Some(id) = text(&answer["details"]["uuid"]) else {
                return Err(GhError::other(
                    OPERATION,
                    "GitHub returned a pending merge request without an identifier.",
                ));
            };
            tokio::time::sleep(Duration::from_secs(1)).await;
            let path = format!("{endpoint}/{id}");
            answer = merge_answer(&self.gh(target, &["api", "--hostname", HOST, &path]).await?)?;
        }
        Err(GhError::other(
            OPERATION,
            "GitHub's asynchronous merge did not finish within five minutes.",
        ))
    }

    pub async fn pull_request_comment(
        &self,
        state: &AppState,
        payload: &Value,
    ) -> Result<Value, Failure> {
        let body = field(payload, "body")?;
        let target = self.target(state, payload, false).await?;
        let posted = self
            .comment(&target.project.root, "pr", &target, body)
            .await;
        self.changed(&target, false);
        posted?;
        let mut result = target.result();
        result["mergeOutcome"] = Value::Null;
        result["workspaceRoot"] = target.project.root.into();
        Ok(result)
    }
}

fn merge_answer(done: &Done) -> Result<Value, GhError> {
    const OPERATION: &str = "runPullRequestAction";
    if done.stdout.trim().is_empty() {
        let code = done.code.map_or("unknown".to_owned(), |it| it.to_string());
        return Err(GhError::other(
            OPERATION,
            match done.stderr.trim() {
                "" => format!(
                    "GitHub returned an empty asynchronous merge response (command exit {code})."
                ),
                said => said.to_owned(),
            },
        ));
    }
    let invalid = "GitHub returned an invalid asynchronous merge response.";
    parse(OPERATION, invalid, &done.stdout)
}

fn stack_entry(raw: &Value) -> Option<Value> {
    let pull = &raw["pullRequest"];
    Some(json!({
        "position": positive(&raw["position"])?,
        "number": positive(&pull["number"])?,
        "title": text(&pull["title"])?,
        "url": text(&pull["url"])?,
        "headBranch": text(&pull["headRefName"])?,
        "baseBranch": text(&pull["baseRefName"])?,
        "state": pull_state(pull),
        "isDraft": pull["isDraft"] == true,
        "mergeability": mergeability(pull),
        "mergeStateStatus": text(&pull["mergeStateStatus"]),
    }))
}

fn refuses_size(detail: &str) -> bool {
    let detail = detail.to_lowercase();
    detail.contains("exceeded the maximum number of files") || detail.contains("too_large")
}

fn misses_commits(detail: &str) -> bool {
    let detail = detail.to_lowercase();
    [
        "bad object",
        "unknown revision",
        "not a valid object name",
        "no merge base",
        "bad revision",
        // What git says for a range whose commits it does not have.
        "invalid symmetric difference expression",
    ]
    .iter()
    .any(|said| detail.contains(said))
}

/// The remote to fetch the pull request from. Its name, not its address: git then uses the
/// login configured for it, and a token in the address never reaches a process list.
async fn fetch_source(cwd: &str, repository: &str) -> String {
    let remotes = git(Call {
        cwd,
        args: &["remote", "-v"],
        ..Default::default()
    });
    let remotes = remotes.await.map(|done| done.stdout).unwrap_or_default();
    let named = remotes.lines().find_map(|line| {
        let (name, rest) = line.split_once('\t')?;
        let url = rest.strip_suffix("(fetch)")?.trim();
        let slug = crate::rpc::projects_and_git::parse_github_remote(url).or_else(|| {
            // An address that carries a login.
            let (scheme, rest) = url.split_once("://")?;
            let address = format!("{scheme}://{}", rest.split_once('@')?.1);
            crate::rpc::projects_and_git::parse_github_remote(&address)
        })?;
        let same = slug["nameWithOwner"]
            .as_str()?
            .eq_ignore_ascii_case(repository);
        (same && !name.starts_with('-')).then(|| name.to_owned())
    });
    named.unwrap_or_else(|| format!("https://{HOST}/{repository}.git"))
}
