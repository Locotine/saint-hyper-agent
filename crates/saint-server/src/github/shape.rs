//! GitHub's answers in the shape the client expects.
use serde_json::{json, Value};

/// A trimmed, non-empty string.
pub(super) fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

pub(super) fn positive(value: &Value) -> Option<i64> {
    value.as_i64().filter(|number| *number > 0)
}

pub(super) fn count(value: &Value) -> u64 {
    value.as_u64().unwrap_or(0)
}

/// The nodes of a GraphQL connection.
pub(super) fn nodes(connection: &Value) -> &[Value] {
    connection["nodes"].as_array().map_or(&[], Vec::as_slice)
}

pub(super) fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn url_component(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => out.push(char::from(byte)),
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                out.push(char::from(byte))
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The avatar of an account. Apps have none that a login leads to.
pub(super) fn avatar_url(login: &str) -> Option<String> {
    (!login.starts_with("app/")).then(|| {
        format!(
            "https://avatars.githubusercontent.com/{}?size=64",
            url_component(login)
        )
    })
}

pub(super) fn actor(raw: &Value) -> Value {
    let login = text(&raw["login"]);
    let Some(name) = login.or_else(|| text(&raw["slug"])) else {
        return Value::Null;
    };
    json!({
        "login": name,
        "name": text(&raw["name"]),
        // A team's slug is not an account: its avatar could show an unrelated user.
        "avatarUrl": text(&raw["avatarUrl"]).map(str::to_owned).or_else(|| avatar_url(login?)),
        "url": text(&raw["url"]),
    })
}

pub(super) fn actors<'a>(raw: impl IntoIterator<Item = &'a Value>) -> Vec<Value> {
    let known = raw.into_iter().map(actor);
    known.filter(|actor| !actor.is_null()).collect()
}

/// A commit can be written with a local git identity, without an account.
fn commit_author(raw: &Value) -> Option<Value> {
    let (login, name) = (text(&raw["login"]), text(&raw["name"]));
    login.or(name)?;
    let url = login
        .filter(|login| !login.starts_with("app/"))
        .map(|login| format!("https://{}/{}", super::cli::HOST, url_component(login)));
    Some(json!({
        "login": login,
        "name": name,
        "avatarUrl": login.and_then(|login| text(&raw["avatarUrl"]).map(str::to_owned).or_else(|| avatar_url(login))),
        "url": login.and_then(|_| text(&raw["url"]).map(str::to_owned).or(url)),
    }))
}

pub(super) fn labels(raw: &[Value]) -> Vec<Value> {
    raw.iter()
        .filter_map(|label| {
            Some(json!({ "name": text(&label["name"])?, "color": text(&label["color"]) }))
        })
        .collect()
}

pub(super) fn pull_state(raw: &Value) -> &'static str {
    match raw["state"].as_str() {
        _ if text(&raw["mergedAt"]).is_some() => "merged",
        Some("MERGED") => "merged",
        Some("CLOSED") => "closed",
        _ => "open",
    }
}

pub(super) fn mergeability(raw: &Value) -> &'static str {
    match raw["mergeable"].as_str() {
        Some("MERGEABLE") => "mergeable",
        Some("CONFLICTING") => "conflicting",
        _ => "unknown",
    }
}

pub(super) fn issue_state(raw: &Value) -> &'static str {
    match raw["state"].as_str() {
        Some("CLOSED") => "closed",
        _ => "open",
    }
}

pub(super) fn issue_state_reason(raw: &Value) -> Option<&'static str> {
    if issue_state(raw) != "closed" {
        return None;
    }
    match text(&raw["stateReason"])?.to_ascii_uppercase().as_str() {
        "COMPLETED" => Some("completed"),
        "NOT_PLANNED" => Some("not-planned"),
        "DUPLICATE" => Some("duplicate"),
        _ => None,
    }
}

/// A commit status has a `state`, a check run a `status` and, once completed, a `conclusion`.
fn check_status(raw: &Value) -> &'static str {
    if let Some(state) = raw["state"].as_str().filter(|state| !state.is_empty()) {
        return match state {
            "SUCCESS" => "success",
            "FAILURE" | "ERROR" => "failure",
            _ => "pending",
        };
    }
    if raw["status"].as_str().is_some_and(|it| it != "COMPLETED") {
        return "pending";
    }
    match raw["conclusion"].as_str() {
        Some("SUCCESS") => "success",
        Some("FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE") => "failure",
        Some("SKIPPED") => "skipped",
        Some("CANCELLED") => "cancelled",
        Some("NEUTRAL" | "STALE") => "neutral",
        _ => "pending",
    }
}

fn check_name(raw: &Value) -> Option<&str> {
    let name = raw["name"].as_str().or_else(|| raw["context"].as_str())?;
    Some(name.trim()).filter(|name| !name.is_empty())
}

fn check_url(raw: &Value) -> Option<&str> {
    raw["detailsUrl"]
        .as_str()
        .or_else(|| raw["targetUrl"].as_str())
}

/// The checks of a pull request as the thread's status shows them.
pub(crate) fn checks(raw: &Value) -> Vec<Value> {
    let rollup = list(&raw["statusCheckRollup"]).iter();
    rollup
        .filter_map(|check| {
            Some(json!({
                "name": check_name(check)?,
                "status": check_status(check),
                "url": check_url(check),
            }))
        })
        .collect()
}

fn detailed_checks(raw: &Value) -> Vec<Value> {
    let rollup = list(&raw["statusCheckRollup"]).iter();
    rollup
        .filter_map(|check| {
            Some(json!({
                "name": check_name(check)?,
                "status": check_status(check),
                "description": text(&check["description"]),
                "url": check_url(check),
                "startedAt": text(&check["startedAt"]),
                "completedAt": text(&check["completedAt"]),
            }))
        })
        .collect()
}

pub(super) fn issue_comments<'a>(raw: impl IntoIterator<Item = &'a Value>) -> Vec<Value> {
    raw.into_iter()
        .enumerate()
        .filter_map(|(index, comment)| {
            let at = comment["createdAt"].as_str().filter(|at| !at.is_empty())?;
            let id = text(&comment["id"]).map(str::to_owned);
            Some(json!({
                "id": id.unwrap_or_else(|| format!("issue-comment-{index}-{at}")),
                "kind": "issue-comment",
                "author": actor(&comment["author"]),
                "body": comment["body"].as_str().unwrap_or(""),
                "createdAt": at,
                "updatedAt": text(&comment["updatedAt"]),
                "url": text(&comment["url"]),
                "path": null,
                "reviewState": null,
            }))
        })
        .collect()
}

fn reviews(raw: &[Value]) -> Vec<Value> {
    raw.iter()
        .enumerate()
        .filter_map(|(index, review)| {
            let at = text(&review["submittedAt"]).or_else(|| text(&review["updatedAt"]))?;
            let id = text(&review["id"]).map(str::to_owned);
            Some(json!({
                "id": id.unwrap_or_else(|| format!("review-{index}-{at}")),
                "kind": "review",
                "author": actor(&review["author"]),
                "body": review["body"].as_str().unwrap_or(""),
                "createdAt": at,
                "updatedAt": text(&review["updatedAt"]),
                "url": text(&review["url"]),
                "path": null,
                "reviewState": text(&review["state"]),
            }))
        })
        .collect()
}

pub(super) fn sort_by_creation(comments: &mut [Value]) {
    comments.sort_by(|a, b| a["createdAt"].as_str().cmp(&b["createdAt"].as_str()));
}

/// Everyone asked for a review and everyone who gave one.
fn reviewers(raw: &Value) -> Vec<Value> {
    let asked = list(&raw["reviewRequests"]).iter();
    let gave = list(&raw["reviews"]).iter().map(|review| &review["author"]);
    let mut found: Vec<Value> = Vec::new();
    for reviewer in actors(asked.chain(gave)) {
        let login = |actor: &Value| actor["login"].as_str().map(str::to_lowercase);
        match found
            .iter_mut()
            .find(|known| login(known) == login(&reviewer))
        {
            Some(known) => *known = reviewer,
            None => found.push(reviewer),
        }
    }
    found
}

/// `gh pr view --json` for the detail panel, or `None` when a field it cannot do without is
/// missing.
pub(super) fn pull_request_detail(raw: &Value) -> Option<Value> {
    let mut comments = issue_comments(list(&raw["comments"]));
    comments.extend(reviews(list(&raw["reviews"])));
    let commits: Option<Vec<Value>> = list(&raw["commits"])
        .iter()
        .map(|commit| {
            let authors = list(&commit["authors"]).iter();
            Some(json!({
                "oid": text(&commit["oid"])?,
                "messageHeadline": text(&commit["messageHeadline"]).unwrap_or(""),
                "messageBody": commit["messageBody"].as_str().unwrap_or(""),
                "committedDate": text(&commit["committedDate"])?,
                "authors": authors.filter_map(commit_author).collect::<Vec<_>>(),
            }))
        })
        .collect();
    Some(json!({
        "number": positive(&raw["number"])?,
        "title": text(&raw["title"])?,
        "url": text(&raw["url"])?,
        "author": actor(&raw["author"]),
        "headBranch": text(&raw["headRefName"])?,
        "baseBranch": text(&raw["baseRefName"])?,
        "state": pull_state(raw),
        "isDraft": raw["isDraft"] == true,
        "additions": count(&raw["additions"]),
        "deletions": count(&raw["deletions"]),
        "createdAt": text(&raw["createdAt"])?,
        "updatedAt": text(&raw["updatedAt"])?,
        "reviewDecision": text(&raw["reviewDecision"]),
        "labels": labels(list(&raw["labels"])),
        "mergeability": mergeability(raw),
        "body": raw["body"].as_str().unwrap_or(""),
        "mergeable": text(&raw["mergeable"]),
        "mergeStateStatus": text(&raw["mergeStateStatus"]),
        "changedFiles": count(&raw["changedFiles"]),
        "mergedAt": text(&raw["mergedAt"]),
        "closedAt": text(&raw["closedAt"]),
        "maintainerCanModify": raw["maintainerCanModify"] == true,
        "reviewers": reviewers(raw),
        "checks": detailed_checks(raw),
        "comments": comments,
        "commits": commits?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_follow_status_before_conclusion() {
        let raw = json!({"statusCheckRollup":[
            {"name":"build","status":"IN_PROGRESS","conclusion":""},
            {"name":"test","status":"COMPLETED","conclusion":"STARTUP_FAILURE","detailsUrl":"https://ci/1"},
            {"context":"legacy","state":"SUCCESS","targetUrl":"https://ci/2"},
            {"status":"COMPLETED","conclusion":"SUCCESS"},
        ]});
        assert_eq!(
            json!(checks(&raw)),
            json!([
                {"name":"build","status":"pending","url":null},
                {"name":"test","status":"failure","url":"https://ci/1"},
                {"name":"legacy","status":"success","url":"https://ci/2"},
            ])
        );
    }

    #[test]
    fn a_team_has_no_avatar_and_a_local_author_no_account() {
        assert_eq!(actor(&json!({"slug":"core"}))["avatarUrl"], Value::Null);
        assert_eq!(
            actor(&json!({"login":"octo cat"}))["avatarUrl"],
            "https://avatars.githubusercontent.com/octo%20cat?size=64"
        );
        let local = commit_author(&json!({"login":"","name":"Me"})).unwrap();
        assert_eq!(
            local,
            json!({"login":null,"name":"Me","avatarUrl":null,"url":null})
        );
        assert!(commit_author(&json!({"login":"","name":""})).is_none());
    }
}
