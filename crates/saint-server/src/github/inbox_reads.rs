//! What the inbox asks GitHub, and how it reads the answers. A full read is two GraphQL
//! documents sent at the same time: the repository's lists and the viewer's `involves:@me`
//! search. Pinned items beyond the list cap use a lookup by number.
use super::{
    cli::{parse, Call, Cli, GhError, HOST},
    shape::{
        actor, actors, count, issue_state, issue_state_reason, labels, list, mergeability, nodes,
        positive, pull_state, text,
    },
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const PAGE: usize = 50;

/// One pull request or issue.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Item {
    pub pull_request: bool,
    pub number: i64,
    /// The entry's own fields; what depends on the viewer and the projects is added later.
    pub fields: Value,
    /// Accounts asked to review; teams are not accounts.
    pub reviewers: Vec<String>,
}

#[derive(Clone, Debug)]
pub(super) struct RateLimit {
    pub remaining: i64,
    pub reset_at: i64,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Snapshot {
    pub viewer: String,
    pub items: Vec<Item>,
    pub truncated_pull_requests: bool,
    pub truncated_issues: bool,
    pub total_pull_requests: u64,
    pub total_issues: u64,
    pub review_requested: HashSet<i64>,
    pub review_requested_count: u64,
    pub involved: HashSet<i64>,
    pub rate_limit: Option<RateLimit>,
}

#[derive(Default)]
pub(super) struct Involvement {
    pub items: Vec<Item>,
    pub numbers: HashSet<i64>,
    pub rate_limit: Option<RateLimit>,
}

pub(super) enum Lookup {
    Found(Item),
    NotFound,
}

/// Which list of a repository is read.
#[derive(Clone, Copy)]
pub(super) struct Listing<'a> {
    pub cwd: &'a str,
    pub repository: &'a str,
    /// `open` or `closed`, which holds merged pull requests too.
    pub state: &'static str,
    /// `updated` or `created`.
    pub sort: &'static str,
}

fn fragments(stacks: bool) -> String {
    let stack = match stacks {
        true => "\n  stackEntry { position }\n  stack { number size baseRefName }",
        false => "",
    };
    format!(
        "fragment InboxActorFields on Actor {{ __typename login avatarUrl url ... on User {{ name }} }}
fragment InboxPullRequestFields on PullRequest {{
  __typename number title url state isDraft additions deletions createdAt updatedAt closedAt mergedAt
  headRefName baseRefName reviewDecision mergeable
  author {{ ...InboxActorFields }}
  reviewRequests(first: 20) {{ nodes {{ requestedReviewer {{ __typename ... on User {{ login }} ... on Team {{ slug }} }} }} }}
  labels(first: 20) {{ nodes {{ name color }} }}
  assignees(first: 10) {{ nodes {{ login avatarUrl url name }} }}
  comments {{ totalCount }}{stack}
}}
fragment InboxIssueFields on Issue {{
  __typename number title url state stateReason createdAt updatedAt closedAt
  author {{ ...InboxActorFields }}
  labels(first: 20) {{ nodes {{ name color }} }}
  assignees(first: 10) {{ nodes {{ login avatarUrl url name }} }}
  comments {{ totalCount }}
}}"
    )
}

fn lists_query(stacks: bool, sort: &str) -> String {
    let order = match sort {
        "created" => "CREATED_AT",
        _ => "UPDATED_AT",
    };
    format!(
        "query($owner: String!, $name: String!, $prStates: [PullRequestState!], $issueStates: [IssueState!], $reviewQuery: String!, $includeReview: Boolean!) {{
  viewer {{ login }}
  rateLimit {{ cost remaining resetAt }}
  repository(owner: $owner, name: $name) {{
    pullRequests(states: $prStates, first: {PAGE}, orderBy: {{field: {order}, direction: DESC}}) {{
      totalCount nodes {{ ...InboxPullRequestFields }}
    }}
    issues(states: $issueStates, first: {PAGE}, orderBy: {{field: {order}, direction: DESC}}) {{
      totalCount nodes {{ ...InboxIssueFields }}
    }}
  }}
  reviewRequested: search(query: $reviewQuery, type: ISSUE, first: {PAGE}) @include(if: $includeReview) {{
    issueCount nodes {{ ... on PullRequest {{ number }} }}
  }}
}}
{}",
        fragments(stacks)
    )
}

fn involvement_query(stacks: bool) -> String {
    format!(
        "query($mineQuery: String!) {{
  rateLimit {{ cost remaining resetAt }}
  mine: search(query: $mineQuery, type: ISSUE, first: {PAGE}) {{
    issueCount nodes {{ __typename ...InboxPullRequestFields ...InboxIssueFields }}
  }}
}}
{}",
        fragments(stacks)
    )
}

fn items_query(numbers: &[i64], stacks: bool) -> String {
    let selections: Vec<String> = numbers
        .iter()
        .map(|number| {
            format!("    item_{number}: issueOrPullRequest(number: {number}) {{ __typename ...InboxPullRequestFields ...InboxIssueFields }}")
        })
        .collect();
    format!(
        "query($owner: String!, $name: String!) {{
  rateLimit {{ cost remaining resetAt }}
  repository(owner: $owner, name: $name) {{
{}
  }}
}}
{}",
        selections.join("\n"),
        fragments(stacks)
    )
}

fn stack(raw: &Value) -> Option<Value> {
    let (stack, position) = (&raw["stack"], positive(&raw["stackEntry"]["position"])?);
    let size = positive(&stack["size"]).filter(|size| position <= *size)?;
    Some(json!({
        "number": positive(&stack["number"])?,
        "size": size,
        "position": position,
        "baseBranch": text(&stack["baseRefName"])?,
    }))
}

/// Reads one row. A malformed one is left out, so it cannot hide the healthy rows beside it.
fn item(raw: &Value) -> Option<Item> {
    let number = positive(&raw["number"])?;
    let mut fields = json!({
        "number": number,
        "title": text(&raw["title"])?,
        "url": text(&raw["url"])?,
        "author": actor(&raw["author"]),
        "labels": labels(nodes(&raw["labels"])),
        "assignees": actors(nodes(&raw["assignees"])),
        "commentCount": count(&raw["comments"]["totalCount"]),
        "createdAt": text(&raw["createdAt"])?,
        "updatedAt": text(&raw["updatedAt"])?,
    });
    let (pull_request, own) = match raw["__typename"].as_str()? {
        "PullRequest" => (
            true,
            json!({
                "headBranch": text(&raw["headRefName"])?,
                "baseBranch": text(&raw["baseRefName"])?,
                "state": pull_state(raw),
                "isDraft": raw["isDraft"] == true,
                "additions": count(&raw["additions"]),
                "deletions": count(&raw["deletions"]),
                "reviewDecision": text(&raw["reviewDecision"]),
                "mergeability": mergeability(raw),
                "stack": stack(raw),
            }),
        ),
        "Issue" => (
            false,
            json!({
                "state": issue_state(raw),
                "stateReason": issue_state_reason(raw),
                "closedAt": text(&raw["closedAt"]),
            }),
        ),
        _ => return None,
    };
    if let (Some(fields), Value::Object(own)) = (fields.as_object_mut(), own) {
        fields.extend(own);
    }
    let asked = nodes(&raw["reviewRequests"]).iter();
    let reviewers = asked
        .map(|request| &request["requestedReviewer"])
        .filter(|reviewer| reviewer["__typename"] != "Team")
        .filter_map(|reviewer| text(&reviewer["login"]).map(str::to_owned))
        .collect();
    Some(Item {
        pull_request,
        number,
        fields,
        reviewers,
    })
}

fn rate_limit(raw: &Value) -> Option<RateLimit> {
    let reset = chrono::DateTime::parse_from_rfc3339(text(&raw["resetAt"])?).ok()?;
    Some(RateLimit {
        remaining: (raw["remaining"].as_f64()?.floor() as i64).max(0),
        reset_at: reset.timestamp_millis(),
    })
}

fn errors(answer: &Value) -> Vec<&Value> {
    let errors = list(&answer["errors"]).iter();
    errors.filter(|error| !error.is_null()).collect()
}

/// A count GitHub gave, or how many rows came when it gave none.
fn total(value: &Value, rows: usize) -> u64 {
    value.as_u64().unwrap_or(rows as u64)
}

fn read_lists(answer: &str) -> Result<Snapshot, GhError> {
    const OPERATION: &str = "listRepositoryInbox";
    let answer = parse(OPERATION, "GitHub CLI returned invalid inbox JSON.", answer)?;
    if let Some(error) = GhError::of_graphql(OPERATION, &errors(&answer)) {
        return Err(error);
    }
    let data = &answer["data"];
    let (Some(viewer), true) = (
        text(&data["viewer"]["login"]),
        data["repository"].is_object(),
    ) else {
        return Err(GhError::other(
            OPERATION,
            "GitHub returned an incomplete inbox response.",
        ));
    };
    let (pulls, issues) = (
        &data["repository"]["pullRequests"],
        &data["repository"]["issues"],
    );
    // Counted before malformed rows are left out.
    let (pull_rows, issue_rows) = (nodes(pulls).len(), nodes(issues).len());
    let total_pull_requests = total(&pulls["totalCount"], pull_rows);
    let total_issues = total(&issues["totalCount"], issue_rows);
    let mut seen = HashSet::new();
    let rows = nodes(pulls).iter().chain(nodes(issues));
    let review = &data["reviewRequested"];
    let review_requested: HashSet<i64> = nodes(review)
        .iter()
        .filter_map(|node| positive(&node["number"]))
        .collect();
    Ok(Snapshot {
        viewer: viewer.to_owned(),
        items: rows
            .filter_map(item)
            .filter(|item| seen.insert(item.number))
            .collect(),
        truncated_pull_requests: total_pull_requests > pull_rows as u64,
        truncated_issues: total_issues > issue_rows as u64,
        total_pull_requests,
        total_issues,
        review_requested_count: total(&review["issueCount"], review_requested.len()),
        review_requested,
        involved: HashSet::new(),
        rate_limit: rate_limit(&data["rateLimit"]),
    })
}

fn read_involvement(answer: &str) -> Result<Involvement, GhError> {
    const OPERATION: &str = "listRepositoryInboxInvolvement";
    let answer = parse(
        OPERATION,
        "GitHub CLI returned invalid inbox involvement JSON.",
        answer,
    )?;
    if let Some(error) = GhError::of_graphql(OPERATION, &errors(&answer)) {
        return Err(error);
    }
    let mine = &answer["data"]["mine"];
    if !mine.is_object() {
        return Err(GhError::other(
            OPERATION,
            "GitHub returned an incomplete inbox involvement response.",
        ));
    }
    let known =
        |node: &&Value| matches!(node["__typename"].as_str(), Some("PullRequest" | "Issue"));
    Ok(Involvement {
        items: nodes(mine).iter().filter_map(item).collect(),
        // A match counts even when its row is malformed.
        numbers: nodes(mine)
            .iter()
            .filter(known)
            .filter_map(|node| positive(&node["number"]))
            .collect(),
        rate_limit: rate_limit(&answer["data"]["rateLimit"]),
    })
}

/// Only a NOT_FOUND error that names one item says it is gone; any other error fails the whole
/// lookup, and a malformed item is left out: absence does not prove deletion.
fn read_items(answer: &str, numbers: &[i64]) -> Result<HashMap<i64, Lookup>, GhError> {
    const OPERATION: &str = "getRepositoryInboxItems";
    let answer = parse(
        OPERATION,
        "GitHub CLI returned invalid inbox item JSON.",
        answer,
    )?;
    let mut missing = HashSet::new();
    let mut other = errors(&answer);
    other.retain(|error| {
        let alias = error["path"][1].as_str();
        let number = alias.and_then(|alias| alias.strip_prefix("item_")?.parse::<i64>().ok());
        match number {
            Some(number) if error["type"] == "NOT_FOUND" && error["path"][0] == "repository" => {
                missing.insert(number);
                false
            }
            _ => true,
        }
    });
    if let Some(error) = GhError::of_graphql(OPERATION, &other) {
        return Err(error);
    }
    let repository = &answer["data"]["repository"];
    if !repository.is_object() {
        return Err(GhError::other(
            OPERATION,
            "GitHub returned an incomplete inbox item response.",
        ));
    }
    let found =
        numbers
            .iter()
            .filter_map(|number| match item(&repository[format!("item_{number}")]) {
                Some(item) if item.number == *number => Some((*number, Lookup::Found(item))),
                _ if missing.contains(number) => Some((*number, Lookup::NotFound)),
                _ => None,
            });
    Ok(found.collect())
}

/// The status and ETag in the answer of `gh api -i`.
fn headers(answer: &str) -> (Option<u16>, Option<String>) {
    let mut lines = answer.lines().take_while(|line| !line.trim().is_empty());
    let status = lines
        .next()
        .filter(|line| line.starts_with("HTTP/"))
        .and_then(|line| line.split_whitespace().nth(1)?.parse().ok());
    let etag = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("etag"))
        .map(|(_, value)| value.trim().to_owned());
    (status, etag.filter(|etag| !etag.is_empty()))
}

pub(super) enum Probe {
    Unchanged,
    Changed(Option<String>),
}

impl Cli {
    /// Asks, without spending the GraphQL budget, whether anything changed since `etag`.
    pub async fn probe(&self, from: Listing<'_>, etag: Option<&str>) -> Result<Probe, GhError> {
        let condition = etag.map(|etag| format!("If-None-Match: {etag}"));
        let path = format!(
            "repos/{}/issues?state=all&sort=updated&direction=desc&per_page=1",
            from.repository
        );
        let mut args = vec!["api", "--hostname", HOST, "-i"];
        if let Some(condition) = &condition {
            args.extend(["-H", condition]);
        }
        args.push(&path);
        let done = self
            .run(Call {
                cwd: from.cwd,
                args: &args,
                // gh fails on a 304; the status line is the answer.
                allow_failure: true,
                ..Default::default()
            })
            .await?;
        match headers(&done.stdout) {
            (Some(304), _) if etag.is_some() => Ok(Probe::Unchanged),
            (Some(200..=299), etag) => Ok(Probe::Changed(etag)),
            (status, _) => {
                let status = match status {
                    Some(status) => format!("HTTP {status}"),
                    None => "no HTTP status".to_owned(),
                };
                Err(GhError::of_run(&format!(
                    "gh api change probe failed ({status}). {}",
                    done.stderr.trim()
                )))
            }
        }
    }

    pub async fn inbox_lists(&self, from: Listing<'_>) -> Result<Snapshot, GhError> {
        let (owner, name) = from.repository.split_once('/').unwrap_or_default();
        let (owner, name) = (format!("owner={owner}"), format!("name={name}"));
        let review = format!(
            "reviewQuery=repo:{} is:pr is:open review-requested:@me",
            from.repository
        );
        let mut vars = vec!["-F", owner.as_str(), "-F", name.as_str()];
        vars.extend(match from.state {
            "open" => &["-f", "prStates[]=OPEN", "-f", "issueStates[]=OPEN"][..],
            _ => &[
                "-f",
                "prStates[]=CLOSED",
                "-f",
                "prStates[]=MERGED",
                "-f",
                "issueStates[]=CLOSED",
            ][..],
        });
        // A closed pull request cannot wait for a review.
        let include = match from.state {
            "open" => "includeReview=true",
            _ => "includeReview=false",
        };
        vars.extend(["-f", review.as_str(), "-F", include]);
        let vars = &vars;
        self.with_stacks(|stacks| async move {
            let query = lists_query(stacks, from.sort);
            read_lists(&self.graphql(from.cwd, &query, vars, false).await?.stdout)
        })
        .await
    }

    pub async fn inbox_involvement(&self, from: Listing<'_>) -> Result<Involvement, GhError> {
        let mine = format!(
            "mineQuery=repo:{} is:{} involves:@me sort:{}-desc",
            from.repository, from.state, from.sort
        );
        let vars = &["-f", mine.as_str()];
        self.with_stacks(|stacks| async move {
            let query = involvement_query(stacks);
            read_involvement(&self.graphql(from.cwd, &query, vars, false).await?.stdout)
        })
        .await
    }

    pub async fn inbox_items(
        &self,
        cwd: &str,
        repository: &str,
        numbers: &[i64],
    ) -> Result<HashMap<i64, Lookup>, GhError> {
        let (owner, name) = repository.split_once('/').unwrap_or_default();
        let (owner, name) = (format!("owner={owner}"), format!("name={name}"));
        let query = items_query(numbers, self.stacks());
        // A missing number makes gh fail although the answer still holds the others.
        let done = self
            .graphql(cwd, &query, &["-F", &owner, "-F", &name], true)
            .await?;
        if !done.ok && !done.stdout.trim_start().starts_with('{') {
            let code = done.code.map_or("null".to_owned(), |code| code.to_string());
            return Err(GhError::of_run(&match done.stderr.trim() {
                "" => format!("gh api graphql failed (code={code})."),
                stderr => stderr.to_owned(),
            }));
        }
        read_items(&done.stdout, numbers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_malformed_row_does_not_hide_the_others() {
        let pull = json!({"__typename":"PullRequest","number":5,"title":" Fix ","url":"https://github.com/a/b/pull/5",
            "createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-02T00:00:00Z","headRefName":"fix","baseRefName":"main",
            "reviewRequests":{"nodes":[{"requestedReviewer":{"__typename":"User","login":"me"}},
                {"requestedReviewer":{"__typename":"Team","slug":"core"}}]},
            "stackEntry":{"position":2},"stack":{"number":1,"size":2,"baseRefName":"main"}});
        let answer = json!({"data":{"viewer":{"login":"me"},"rateLimit":{"remaining":4000,"resetAt":"2026-01-01T01:00:00Z"},
            "repository":{"pullRequests":{"totalCount":3,"nodes":[pull,{"__typename":"PullRequest","number":6}]},
                "issues":{"nodes":[]}},
            "reviewRequested":{"issueCount":1,"nodes":[{"number":5}]}}});
        let read = read_lists(&answer.to_string()).unwrap();
        assert_eq!(read.items.len(), 1);
        assert_eq!(read.items[0].fields["title"], "Fix");
        assert_eq!(read.items[0].reviewers, ["me"]);
        assert_eq!(read.items[0].fields["stack"]["position"], 2);
        assert!(read.truncated_pull_requests && !read.truncated_issues);
        assert_eq!(read.total_pull_requests, 3);
    }

    #[test]
    fn only_a_named_not_found_says_an_item_is_gone() {
        let answer = json!({"data":{"repository":{"item_7":null,"item_8":null}},
            "errors":[{"type":"NOT_FOUND","path":["repository","item_7"],"message":"gone"}]});
        let read = read_items(&answer.to_string(), &[7, 8]).unwrap();
        assert!(matches!(read.get(&7), Some(Lookup::NotFound)));
        assert!(!read.contains_key(&8));
        let answer =
            json!({"data":{"repository":{}},"errors":[{"type":"FORBIDDEN","message":"no"}]});
        assert!(read_items(&answer.to_string(), &[7]).is_err());
    }

    #[test]
    fn the_probe_reads_the_status_line() {
        assert_eq!(
            headers("HTTP/2.0 200 OK\r\nEtag: W/\"a\"\r\n\r\n[]"),
            (Some(200), Some("W/\"a\"".to_owned()))
        );
        assert_eq!(headers("HTTP/2.0 304 Not Modified\r\n\r\n").0, Some(304));
        assert_eq!(headers("[]").0, None);
    }
}
