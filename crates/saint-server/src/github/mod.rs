//! The GitHub inbox and pull requests of the user's projects, read through the `gh` CLI.
mod cache;
mod cli;
mod inbox;
mod inbox_reads;
mod provision;
mod pull_requests;
pub(crate) mod shape;
mod snapshots;
#[cfg(all(test, unix))]
mod tests;

pub(crate) use provision::provision;
pub(crate) use pull_requests::review_comments;

use crate::{
    rpc::{projects_and_git::github_repositories, server_and_provider::load_settings},
    rpc_ws::RpcError,
    AppState,
};
use cache::Cache;
use cli::{Cli, GhError, Reason};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc, time::Duration};

/// How long the detail of one pull request or issue is shared.
const DETAIL_TTL: Duration = Duration::from_secs(60);
const REPOSITORIES_TTL: Duration = Duration::from_secs(5 * 60);

type Lookups = Arc<HashMap<i64, inbox_reads::Lookup>>;

/// Everything the server remembers about GitHub.
pub(crate) struct GitHub {
    cli: Cli,
    snapshots: snapshots::Snapshots,
    /// The repositories of a project's folder; a folder that could not be read is a failure.
    repositories: Cache<Vec<String>>,
    pins: Cache<Lookups>,
    issues: Cache<Value>,
    pull_requests: Cache<Value>,
    merge_methods: Cache<Value>,
}

impl Default for GitHub {
    fn default() -> Self {
        Self {
            cli: Cli::default(),
            snapshots: Default::default(),
            repositories: Cache::new(256, REPOSITORIES_TTL),
            pins: Cache::new(64, Duration::from_millis(snapshots::FRESH_MS as u64)),
            issues: Cache::new(64, DETAIL_TTL),
            pull_requests: Cache::new(64, DETAIL_TTL),
            merge_methods: Cache::new(64, Duration::from_secs(5 * 60)),
        }
    }
}

#[derive(Debug)]
pub(crate) enum Failure {
    GitHub(GhError),
    /// Every repository is rate-limited and there is nothing older to show.
    RateLimited {
        retry_at: String,
    },
    Other(String),
}

impl From<GhError> for Failure {
    fn from(error: GhError) -> Self {
        Self::GitHub(error)
    }
}

impl From<Failure> for RpcError {
    fn from(failure: Failure) -> Self {
        let unavailable = |reason: &str, message: String| {
            Self::with_tag("PullRequestsUnavailableError", message)
                .with_extra_field("reason", reason.into())
        };
        match failure {
            Failure::RateLimited { retry_at } => unavailable(
                "rate-limited",
                "GitHub rate limit reached. Code review will refresh after the limit resets."
                    .into(),
            )
            .with_extra_field("retryAt", retry_at.into()),
            Failure::GitHub(error) => match error.reason {
                Reason::NotInstalled => unavailable("gh-not-installed", error.detail),
                Reason::NotAuthenticated => unavailable("gh-not-authenticated", error.detail),
                Reason::RateLimited => unavailable("rate-limited", error.detail),
                Reason::Other => Self::exception("Error", error.message()),
            },
            Failure::Other(message) => Self::exception("Error", message),
        }
    }
}

fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[derive(Clone, Debug)]
pub(super) struct Project {
    pub id: String,
    pub title: String,
    pub root: String,
    /// Changes with any project, so a folder is read again after one was added or edited.
    projects: String,
}

/// The user's live projects; chats and studio folders have no pull requests.
fn projects(state: &AppState) -> Result<Vec<Project>, Failure> {
    let unavailable = || Failure::Other("Saint database unavailable.".into());
    let db = state.db.as_ref().ok_or_else(unavailable)?;
    let rows = db
        .lock()
        .map_err(|_| unavailable())?
        .list_projects_json()
        .map_err(|error| Failure::Other(error.to_string()))?;
    let field = |row: &Value, key: &str| row[key].as_str().unwrap_or_default().to_owned();
    let last = rows.iter().map(|row| field(row, "updatedAt")).max();
    let edition = format!("{} {}", rows.len(), last.unwrap_or_default());
    Ok(rows
        .iter()
        .filter(|row| row["kind"] == "project")
        .map(|row| Project {
            id: field(row, "id"),
            title: field(row, "title"),
            root: field(row, "workspaceRoot"),
            projects: edition.clone(),
        })
        .collect())
}

fn field<'a>(payload: &'a Value, key: &str) -> Result<&'a str, Failure> {
    payload[key]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Failure::Other(format!("Missing required field: {key}")))
}

/// What a request names: a project, one of its repositories, and a number there.
pub(crate) struct Target {
    pub project: Project,
    pub repository: String,
    pub number: i64,
}

impl Target {
    /// `<repository>\0<number>`, the key of one pull request or issue.
    fn key(&self) -> String {
        format!("{}\0{}", self.repository.to_lowercase(), self.number)
    }

    pub fn result(&self) -> Value {
        serde_json::json!({
            "projectId": self.project.id,
            "repository": self.repository,
            "number": self.number,
        })
    }
}

impl GitHub {
    #[cfg(test)]
    #[cfg_attr(windows, allow(dead_code))]
    fn with_program(program: std::path::PathBuf) -> Self {
        let mut github = Self::default();
        github.cli.program = program;
        github
    }

    /// The GitHub repositories of a project's folder, the one it works with first.
    async fn repositories(&self, project: &Project) -> Result<Vec<String>, String> {
        let key = format!("{}\0{}\0{}", project.root, project.id, project.projects);
        let read = async {
            let found = github_repositories(&project.root)
                .await
                .map_err(|error| GhError::other("githubRepositories", error))?;
            let names = found.iter().filter_map(|it| it["nameWithOwner"].as_str());
            Ok(names.map(str::to_owned).collect())
        };
        let found = self.repositories.get(&key, read).await;
        found.map_err(|error| error.detail)
    }

    fn forget_repositories(&self, project: &Project) {
        let prefix = format!("{}\0", project.root);
        self.repositories.invalidate_prefix(&prefix);
    }

    /// Checks that the project is live and the repository is one of its remotes, before any
    /// `gh` command runs. With `anywhere` the repository only has to be well formed: a pin
    /// can outlive its remote.
    pub async fn target(
        &self,
        state: &AppState,
        payload: &Value,
        anywhere: bool,
    ) -> Result<Target, Failure> {
        let id = field(payload, "projectId")?;
        let asked = field(payload, "repository")?;
        let number = shape::positive(&payload["number"])
            .ok_or_else(|| Failure::Other("Missing required field: number".into()))?;
        let project = projects(state)?
            .into_iter()
            .find(|project| project.id == id)
            .ok_or_else(|| Failure::Other("Project not found.".into()))?;
        if !crate::pr_auto_fix::is_valid_github_repo_name_with_owner(asked) {
            return Err(Failure::Other("Invalid GitHub repository identity.".into()));
        }
        let repository = match anywhere {
            true => asked.to_owned(),
            false => self
                .repositories(&project)
                .await
                .map_err(Failure::Other)?
                .into_iter()
                .find(|known| known.eq_ignore_ascii_case(asked))
                .ok_or_else(|| {
                    Failure::Other(
                        "GitHub repository does not belong to the selected project.".into(),
                    )
                })?,
        };
        Ok(Target {
            project,
            repository,
            number,
        })
    }

    /// Drops what is remembered of a repository after something in it changed.
    fn changed(&self, target: &Target, whole_repository: bool) {
        self.snapshots.invalidate(&target.repository);
        let repository = format!("{}\0", target.repository.to_lowercase());
        self.pins.invalidate_prefix(&repository);
        self.issues.invalidate_prefix(&repository);
        // A stacked merge changes every pull request below the merged one.
        self.pull_requests
            .invalidate_prefix(&match whole_repository {
                true => repository,
                false => format!("{}\0", target.key()),
            });
    }
}

fn include_upstreams(state: &AppState) -> bool {
    load_settings(state)["githubInboxIncludeUpstreams"] == true
}
