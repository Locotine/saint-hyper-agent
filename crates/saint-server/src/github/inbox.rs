//! The inbox: one list over every project's repositories (TypeScript `GitHubInboxService`).
use super::{
    cli::{parse, Call, GhError, Reason, HOST, READ_SLOTS},
    field,
    inbox_reads::{Item, Listing, Lookup, Snapshot},
    include_upstreams, iso, projects,
    shape::{
        actor, actors, issue_comments, issue_state, issue_state_reason, labels, nodes, positive,
        sort_by_creation, text,
    },
    snapshots::summary,
    Failure, GitHub, Lookups, Project,
};
use crate::AppState;
use futures_util::{stream, StreamExt, TryStreamExt};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

/// Lookups of pinned items one list may make.
const MAX_PIN_LOOKUPS: usize = 24;

const ISSUE_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    issue(number: $number) {
      number title url body state stateReason createdAt updatedAt closedAt
      author { login avatarUrl url ... on User { name } }
      assignees(first: 100) { nodes { login avatarUrl url name } }
      labels(first: 100) { nodes { name color } }
      comments(first: 100) {
        totalCount pageInfo { hasNextPage }
        nodes { id body url createdAt author { login avatarUrl url ... on User { name } } }
      }
    }
  }
}";

/// A pin: project, repository in lower case, number.
type Pin = (String, String, i64);

/// A repository and the projects that have it, in the order they were found.
struct Shared<'a> {
    repository: String,
    projects: Vec<&'a Project>,
}

/// What a row needs besides the item itself.
struct Rows<'a> {
    shared: &'a Shared<'a>,
    snapshot: &'a Snapshot,
    pins: &'a HashSet<Pin>,
}

fn same_login(actor: &Value, viewer: &str) -> bool {
    actor["login"]
        .as_str()
        .is_some_and(|login| login.trim().to_lowercase() == viewer.trim().to_lowercase())
}

impl Rows<'_> {
    /// One row for the item, with every project that has its repository.
    fn row(&self, item: &Item) -> Value {
        let (snapshot, viewer) = (self.snapshot, self.snapshot.viewer.as_str());
        let repository = self.shared.repository.to_lowercase();
        let pinned = |project: &Project| {
            let pin = (project.id.clone(), repository.clone(), item.number);
            self.pins.contains(&pin)
        };
        let mut contexts: Vec<(&Project, bool)> = self
            .shared
            .projects
            .iter()
            .map(|project| (*project, pinned(project)))
            .collect();
        contexts
            .sort_by_cached_key(|(project, _)| (project.title.to_lowercase(), project.id.clone()));
        // A worktree project named after the branch is where the pull request opens.
        let branch = item.fields["headBranch"].as_str().map(str::to_lowercase);
        let (preferred, _) = contexts
            .iter()
            .find(|(it, _)| Some(it.title.trim().to_lowercase()) == branch)
            .unwrap_or(&contexts[0]);
        let authored = same_login(&item.fields["author"], viewer);
        let assignees = item.fields["assignees"].as_array();
        let assigned = assignees.is_some_and(|all| all.iter().any(|it| same_login(it, viewer)));
        let mut row = json!({
            "kind": if item.pull_request { "pullRequest" } else { "issue" },
            "projectId": preferred.id,
            "projectTitle": preferred.title,
            "projectContexts": contexts.iter().map(|(project, pinned)| json!({
                "projectId": project.id, "projectTitle": project.title, "isPinned": pinned,
            })).collect::<Vec<_>>(),
            "repository": self.shared.repository,
            "isPinned": contexts.iter().any(|(_, pinned)| *pinned),
            "viewerInvolvement": {
                "authored": authored,
                "assigned": assigned,
                "involved": authored || assigned || snapshot.involved.contains(&item.number),
            },
        });
        if item.pull_request {
            let asked = item.reviewers.iter();
            let asked = asked.map(|login| login.to_lowercase());
            let asked = asked.into_iter().any(|it| it == viewer.to_lowercase());
            row["viewerReviewRequested"] =
                (!authored && (asked || snapshot.review_requested.contains(&item.number))).into();
        }
        if let (Some(row), Some(fields)) = (row.as_object_mut(), item.fields.as_object()) {
            row.extend(fields.clone());
        }
        row
    }
}

fn problem(project: &Project, repository: Option<&str>, message: String) -> Value {
    json!({
        "projectId": project.id,
        "projectTitle": project.title,
        "repository": repository,
        "message": message,
        "reason": "unavailable",
        "retryAt": null,
        "showingCachedData": false,
    })
}

fn pins(state: &AppState) -> Result<HashSet<Pin>, Failure> {
    let unavailable = || Failure::Other("Saint database unavailable.".into());
    let db = state.db.as_ref().ok_or_else(unavailable)?;
    let pins = db
        .lock()
        .map_err(|_| unavailable())?
        .list_pull_request_pins();
    pins.map_err(|error| Failure::Other(error.to_string()))
        .map(|pins| {
            let lower = pins.into_iter();
            lower
                .map(|(project, repository, number)| (project, repository.to_lowercase(), number))
                .collect()
        })
}

fn unpin(state: &AppState, (project, repository, number): &Pin) -> Result<(), String> {
    let db = state.db.as_ref().ok_or("Saint database unavailable.")?;
    let db = db.lock().map_err(|_| "Saint database unavailable.")?;
    db.set_pull_request_pin(project, repository, *number, false)
        .map(drop)
        .map_err(|error| error.to_string())
}

impl GitHub {
    pub async fn list(&self, state: &AppState, payload: &Value) -> Result<Value, Failure> {
        let listed = match payload["state"].as_str() {
            Some("closed") => "closed",
            _ => "open",
        };
        let sort = match payload["sort"].as_str() {
            Some("created") => "created",
            _ => "updated",
        };
        let refresh = payload["forceRefresh"] == true;
        let projects = projects(state)?;
        if refresh {
            projects.iter().for_each(|it| self.forget_repositories(it));
        }
        // Made before they are streamed: a closure inside the stream is not `Send` here.
        let reads: Vec<_> = projects.iter().map(|it| self.repositories(it)).collect();
        let resolved: Vec<Result<Vec<String>, String>> =
            stream::iter(reads).buffered(6).collect().await;

        let mut errors = Vec::new();
        let mut pinned = pins(state)?;
        pinned.retain(|(id, _, _)| projects.iter().any(|project| project.id == *id));
        for (project, found) in projects.iter().zip(&resolved) {
            match found {
                Err(error) => {
                    let message = match error.trim() {
                        "" => "Repository lookup failed.".to_owned(),
                        error => error.to_owned(),
                    };
                    errors.push(problem(project, None, message));
                }
                // A complete list of remotes proves that a pin's repository is gone.
                Ok(repositories) => {
                    let gone: Vec<Pin> = pinned
                        .iter()
                        .filter(|(id, repository, _)| {
                            *id == project.id
                                && !repositories
                                    .iter()
                                    .any(|it| it.eq_ignore_ascii_case(repository))
                        })
                        .cloned()
                        .collect();
                    for pin in gone {
                        if let Err(error) = unpin(state, &pin) {
                            let message = format!("Stale pin cleanup failed: {error}");
                            errors.push(problem(project, Some(&pin.1), message));
                        }
                    }
                }
            }
        }
        let incomplete = resolved.iter().any(Result::is_err);

        let per_project = match include_upstreams(state) {
            true => usize::MAX,
            false => 1,
        };
        let mut shared: Vec<Shared<'_>> = Vec::new();
        for (project, found) in projects.iter().zip(&resolved) {
            for repository in found.iter().flatten().take(per_project) {
                let known = shared
                    .iter_mut()
                    .find(|it| it.repository.eq_ignore_ascii_case(repository));
                match known {
                    Some(known) => known.projects.push(project),
                    None => shared.push(Shared {
                        repository: repository.clone(),
                        projects: vec![project],
                    }),
                }
            }
        }
        let budget = || {
            let limit = self.snapshots.rate_limit();
            limit.map(|it| json!({"remaining": it.remaining, "resetAt": iso(it.reset_at)}))
        };
        if shared.is_empty() {
            return Ok(json!({
                "viewer": null,
                "items": [],
                "errors": errors,
                "repositoryBatches": [],
                "rateLimit": budget(),
                "reviewRequestedCount": 0,
                "reviewRequestedCountIncomplete": incomplete,
            }));
        }

        let reads: Vec<_> = shared
            .iter()
            .map(|it| {
                let from = Listing {
                    cwd: &it.projects[0].root,
                    repository: &it.repository,
                    state: listed,
                    sort,
                };
                self.snapshots.load(&self.cli, from, refresh)
            })
            .collect();
        let loads: Vec<_> = stream::iter(reads)
            .buffered(READ_SLOTS)
            .try_collect()
            .await?;

        // Nothing to show, and only because of the limit: one clear state for the whole view.
        let waits = loads.iter().map(|load| {
            let stale = load.stale.as_ref().filter(|_| load.entry.is_none())?;
            let limited = stale.error.reason == Reason::RateLimited;
            limited.then_some(stale.retry_at.unwrap_or(0))
        });
        if let Some(waits) = waits.collect::<Option<Vec<i64>>>() {
            return Err(Failure::RateLimited {
                retry_at: iso(waits.into_iter().max().unwrap_or(0)),
            });
        }

        let mut items: Vec<Value> = Vec::new();
        let mut present: HashSet<Pin> = HashSet::new();
        let mut batches = Vec::new();
        let mut viewer = None;
        let (mut reviews, mut reviews_incomplete) = (0, incomplete);
        let mut recoverable = Vec::new();
        for (shared, load) in shared.iter().zip(&loads) {
            if let Some(stale) = &load.stale {
                for project in &shared.projects {
                    let mut error =
                        problem(project, Some(&shared.repository), summary(&stale.error));
                    if stale.error.reason == Reason::RateLimited {
                        error["reason"] = "rate-limited".into();
                    }
                    error["retryAt"] = stale.retry_at.map(iso).into();
                    error["showingCachedData"] = load.entry.is_some().into();
                    errors.push(error);
                }
            }
            let Some(entry) = &load.entry else {
                reviews_incomplete = true;
                continue;
            };
            let snapshot = &entry.snapshot;
            viewer.get_or_insert_with(|| snapshot.viewer.clone());
            let rows = Rows {
                shared,
                snapshot,
                pins: &pinned,
            };
            let key = shared.repository.to_lowercase();
            for item in &snapshot.items {
                items.push(rows.row(item));
                for project in &shared.projects {
                    present.insert((project.id.clone(), key.clone(), item.number));
                }
            }
            batches.push(json!({
                "repository": shared.repository,
                "projectIds": shared.projects.iter().map(|it| &it.id).collect::<Vec<_>>(),
                "truncatedPullRequests": snapshot.truncated_pull_requests,
                "truncatedIssues": snapshot.truncated_issues,
                "totalPullRequests": snapshot.total_pull_requests,
                "totalIssues": snapshot.total_issues,
                "fetchedAt": iso(entry.fetched_at),
            }));
            if listed == "open" {
                reviews += snapshot.review_requested_count;
            }
            if snapshot.truncated_pull_requests || snapshot.truncated_issues {
                recoverable.push((rows, entry.fetched_at));
            }
        }
        let (found, more) = self
            .recover_pins(state, listed, &recoverable, &pinned, &present)
            .await?;
        items.extend(found);
        errors.extend(more);
        // Pinned work first, then the newest change.
        let order = |item: &Value| {
            let at = item["updatedAt"].as_str().unwrap_or_default().to_owned();
            std::cmp::Reverse((item["isPinned"] == true, at))
        };
        items.sort_by_cached_key(order);
        Ok(json!({
            "viewer": viewer,
            "items": items,
            "errors": errors,
            "repositoryBatches": batches,
            "rateLimit": budget(),
            "reviewRequestedCount": reviews,
            "reviewRequestedCountIncomplete": reviews_incomplete,
        }))
    }

    /// Finds pinned items that fall outside a capped list. A pin has no kind, so GitHub is
    /// asked for "issue or pull request #n". Only its answer that there is none removes the
    /// pin; any failure keeps it for a later try.
    async fn recover_pins(
        &self,
        state: &AppState,
        listed: &str,
        truncated: &[(Rows<'_>, i64)],
        pinned: &HashSet<Pin>,
        present: &HashSet<Pin>,
    ) -> Result<(Vec<Value>, Vec<Value>), GhError> {
        // One lookup serves every project that pinned the same item.
        let mut wanted: BTreeMap<(usize, i64), Vec<(&Project, &Pin)>> = BTreeMap::new();
        let mut missing: Vec<&Pin> = pinned.difference(present).collect();
        missing.sort();
        for pin in missing {
            for (index, (rows, _)) in truncated.iter().enumerate() {
                let owner = rows.shared.projects.iter().find(|it| it.id == pin.0);
                if let Some(owner) =
                    owner.filter(|_| rows.shared.repository.eq_ignore_ascii_case(&pin.1))
                {
                    wanted.entry((index, pin.2)).or_default().push((owner, pin));
                }
            }
        }
        // The same trouble is told once per project.
        let mut errors: BTreeMap<(String, String), Value> = BTreeMap::new();
        let mut tell = |project: &Project, repository: &str, message: String| {
            let error = problem(project, Some(repository), message.clone());
            errors.insert((project.id.clone(), message), error);
        };
        for (project, pin) in wanted.values().skip(MAX_PIN_LOOKUPS).flatten() {
            tell(project, &pin.1, format!(
                "Pinned item recovery was limited to {MAX_PIN_LOOKUPS} items. Unpin items you no longer need to recover the rest."
            ));
        }
        let wanted: BTreeMap<_, _> = wanted.into_iter().take(MAX_PIN_LOOKUPS).collect();
        let mut numbers: BTreeMap<usize, Vec<i64>> = BTreeMap::new();
        for (index, number) in wanted.keys() {
            numbers.entry(*index).or_default().push(*number);
        }
        let lookups: Vec<_> = numbers
            .into_iter()
            .map(|(index, numbers)| async move {
                let (rows, fetched_at) = &truncated[index];
                let repository = &rows.shared.repository;
                let names: Vec<String> = numbers.iter().map(i64::to_string).collect();
                // One lookup per read of the list, not one per poll of every client.
                let key = format!(
                    "{}\0{listed}\0{fetched_at}\0{}",
                    repository.to_lowercase(),
                    names.join(",")
                );
                let cwd = &rows.shared.projects[0].root;
                let ask = self.cli.inbox_items(cwd, repository, &numbers);
                let load = async { self.cli.read(ask).await.map(Arc::new) };
                (index, self.pins.get(&key, load).await)
            })
            .collect();
        let answers: HashMap<usize, Result<Lookups, GhError>> =
            stream::iter(lookups).buffer_unordered(3).collect().await;
        let mut items = Vec::new();
        for ((index, number), pins) in &wanted {
            let (rows, _) = &truncated[*index];
            match &answers[index] {
                Err(error) if error.is_global() => return Err(error.clone()),
                Err(error) => {
                    for (project, _) in pins {
                        let message = format!(
                            "Pinned #{number} could not be recovered: {}",
                            summary(error)
                        );
                        tell(project, &rows.shared.repository, message);
                    }
                }
                Ok(found) => match found.get(number) {
                    Some(Lookup::NotFound) => {
                        for (project, pin) in pins {
                            if let Err(error) = unpin(state, pin) {
                                let message =
                                    format!("Missing pinned item cleanup failed: {error}");
                                tell(project, &pin.1, message);
                            }
                        }
                    }
                    // A pin of the other list, such as a merged pull request, stays out.
                    Some(Lookup::Found(item))
                        if (item.fields["state"] == "open") == (listed == "open") =>
                    {
                        items.push(rows.row(item));
                    }
                    _ => {}
                },
            }
        }
        Ok((items, errors.into_values().collect()))
    }

    pub async fn issue_detail(&self, state: &AppState, payload: &Value) -> Result<Value, Failure> {
        let target = self.target(state, payload, false).await?;
        let key = target.key();
        if payload["forceRefresh"] == true {
            self.issues.invalidate(&key);
        }
        let load =
            self.cli
                .read(self.read_issue(&target.project.root, &target.repository, target.number));
        let mut detail = self.issues.get(&key, load).await?;
        detail["projectId"] = target.project.id.into();
        detail["projectTitle"] = target.project.title.into();
        detail["workspaceRoot"] = target.project.root.into();
        detail["repository"] = target.repository.into();
        Ok(detail)
    }

    async fn read_issue(&self, cwd: &str, repository: &str, number: i64) -> Result<Value, GhError> {
        const OPERATION: &str = "getIssueDetail";
        const INVALID: &str = "GitHub CLI returned invalid issue JSON.";
        let (owner, name) = repository.split_once('/').unwrap_or_default();
        let vars = [
            format!("owner={owner}"),
            format!("name={name}"),
            format!("number={number}"),
        ];
        let vars = ["-F", &vars[0], "-F", &vars[1], "-F", &vars[2]];
        let done = self.cli.graphql(cwd, ISSUE_QUERY, &vars, false).await?;
        let answer = parse(OPERATION, INVALID, &done.stdout)?;
        issue(&answer["data"]["repository"]["issue"])
            .ok_or_else(|| GhError::other(OPERATION, INVALID))
    }

    pub async fn issue_comment(&self, state: &AppState, payload: &Value) -> Result<Value, Failure> {
        let body = field(payload, "body")?;
        let target = self.target(state, payload, false).await?;
        let posted = self
            .comment(&target.project.root, "issue", &target, body)
            .await;
        self.changed(&target, false);
        posted?;
        let mut result = target.result();
        result["workspaceRoot"] = target.project.root.into();
        Ok(result)
    }

    /// Posts a comment on an `issue` or a `pr`. The text goes over stdin: arguments show in
    /// process lists and come back inside error messages.
    pub(super) async fn comment(
        &self,
        cwd: &str,
        kind: &str,
        target: &super::Target,
        body: &str,
    ) -> Result<(), GhError> {
        let (number, repository) = (
            target.number.to_string(),
            format!("{HOST}/{}", target.repository),
        );
        let args = [
            kind,
            "comment",
            &number,
            "--repo",
            &repository,
            "--body-file",
            "-",
        ];
        let call = Call {
            cwd,
            args: &args,
            stdin: Some(body),
            ..Default::default()
        };
        self.cli.run(call).await.map(drop)
    }
}

fn issue(raw: &Value) -> Option<Value> {
    let total = raw["comments"]["totalCount"].as_u64()?;
    let more = raw["comments"]["pageInfo"]["hasNextPage"].as_bool()?;
    let mut comments = issue_comments(nodes(&raw["comments"]).iter().filter(|it| !it.is_null()));
    sort_by_creation(&mut comments);
    Some(json!({
        "number": positive(&raw["number"])?,
        "title": text(&raw["title"])?,
        "url": text(&raw["url"])?,
        "author": actor(&raw["author"]),
        "state": issue_state(raw),
        "stateReason": issue_state_reason(raw),
        "labels": labels(nodes(&raw["labels"])),
        "assignees": actors(nodes(&raw["assignees"])),
        "commentCount": total,
        "createdAt": text(&raw["createdAt"])?,
        "updatedAt": text(&raw["updatedAt"])?,
        "closedAt": text(&raw["closedAt"]),
        "body": raw["body"].as_str().unwrap_or(""),
        "commentsTruncated": more || (comments.len() as u64) < total,
        "comments": comments,
    }))
}
