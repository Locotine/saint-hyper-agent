//! Runs `gh` for the inbox and pull requests: one read queue, one rate-limit pause, and errors
//! the client can tell apart (TypeScript `git/Layers/GitHubCli.ts`, `git/githubReadGate.ts`).
use crate::rpc::{features::flow_gate::is_control_plane_key, projects_and_git::no_window_cmd};
use serde_json::Value;
use std::{
    future::Future,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicI64, Ordering},
    time::Duration,
};
use tokio::sync::Semaphore;

pub(super) const HOST: &str = "github.com";
/// Concurrent GitHub reads of the whole server. What the user asks for does not wait here.
pub(super) const READ_SLOTS: usize = 6;
/// Pause after a rate-limit error, which carries no reset time.
pub(super) const RATE_LIMIT_PAUSE_MS: i64 = 60_000;
pub(super) const RATE_LIMITED: &str =
    "GitHub rate limit reached. Saint will retry after the limit resets.";
const LIMIT: Duration = Duration::from_secs(30);
pub(super) const OUTPUT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Reason {
    NotInstalled,
    NotAuthenticated,
    RateLimited,
    Other,
}

#[derive(Clone, Debug)]
pub(crate) struct GhError {
    pub operation: &'static str,
    pub detail: String,
    pub reason: Reason,
}

fn is_rate_limit(message: &str) -> bool {
    let lower = message.to_lowercase();
    // Phrases, not the bare word: a command line echoed into the message can hold a GraphQL
    // document that selects `rateLimit`.
    [
        "api rate limit",
        "secondary rate limit",
        "rate limit exceeded",
        "rate limit already exceeded",
        "http 429",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
        || (lower.contains("http 403") && lower.contains("rate limit"))
}

impl GhError {
    pub fn other(operation: &'static str, detail: impl Into<String>) -> Self {
        Self {
            operation,
            detail: detail.into(),
            reason: Reason::Other,
        }
    }

    pub fn message(&self) -> String {
        format!("GitHub CLI failed in {}: {}", self.operation, self.detail)
    }

    /// `gh` itself is not set up, so no repository can be read.
    pub fn is_global(&self) -> bool {
        matches!(self.reason, Reason::NotInstalled | Reason::NotAuthenticated)
    }

    /// Reads what a failed run says.
    pub fn of_run(message: &str) -> Self {
        let lower = message.to_lowercase();
        let any = |phrases: &[&str]| phrases.iter().any(|phrase| lower.contains(phrase));
        let (reason, detail) = if any(&[
            "authentication failed",
            "not logged in",
            "gh auth login",
            "no oauth token",
            "bad credentials",
            "http 401",
            "401 unauthorized",
        ]) {
            (
                Reason::NotAuthenticated,
                "GitHub CLI is not authenticated. Run `gh auth login` and retry.".to_owned(),
            )
        } else if is_rate_limit(message) {
            (Reason::RateLimited, RATE_LIMITED.to_owned())
        } else if any(&[
            "could not resolve to a pullrequest",
            "repository.pullrequest",
            "no pull requests found for branch",
            "pull request not found",
        ]) {
            (
                Reason::Other,
                "Pull request not found. Check the PR number or URL and try again.".to_owned(),
            )
        } else {
            (
                Reason::Other,
                format!("GitHub CLI command failed: {message}"),
            )
        };
        Self {
            operation: "execute",
            detail,
            reason,
        }
    }

    /// The failure GitHub reports inside a GraphQL answer.
    pub fn of_graphql(operation: &'static str, errors: &[&Value]) -> Option<Self> {
        if errors.is_empty() {
            return None;
        }
        let limited = errors.iter().any(|error| {
            matches!(error["type"].as_str(), Some("RATE_LIMITED" | "RATE_LIMIT"))
                || error["message"].as_str().is_some_and(is_rate_limit)
        });
        if limited {
            return Some(Self {
                operation,
                detail: RATE_LIMITED.into(),
                reason: Reason::RateLimited,
            });
        }
        let messages: Vec<&str> = errors
            .iter()
            .filter_map(|error| error["message"].as_str().map(str::trim))
            .filter(|message| !message.is_empty())
            .collect();
        Some(Self::other(
            operation,
            match messages.is_empty() {
                true => "GitHub GraphQL returned errors.".to_owned(),
                false => format!("GitHub GraphQL returned errors: {}", messages.join("; ")),
            },
        ))
    }
}

/// One `gh` command.
#[derive(Default)]
pub(super) struct Call<'a> {
    pub cwd: &'a str,
    pub args: &'a [&'a str],
    /// What the user wrote goes here, never into `args`, which every process list shows.
    pub stdin: Option<&'a str>,
    pub allow_failure: bool,
    /// Keep the first [`OUTPUT_BYTES`] instead of failing on a longer answer.
    pub truncate: bool,
    pub limit: Option<Duration>,
    pub env: &'a [(&'a str, &'a str)],
    /// Gets the output as it comes.
    pub seen: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
}

pub(super) struct Done {
    pub ok: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

/// Runs `command` as `label args`, with the errors of TypeScript `runProcess`.
async fn run(
    mut command: tokio::process::Command,
    label: &str,
    call: &Call<'_>,
) -> Result<Done, String> {
    if !std::path::Path::new(call.cwd).is_dir() {
        return Err(format!("Working directory not found: {}", call.cwd));
    }
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(is_control_plane_key) {
            command.env_remove(key);
        }
    }
    command
        .args(call.args)
        .envs(call.env.iter().copied())
        .current_dir(call.cwd);
    let line = || format!("{label} {}", call.args.join(" "));
    let limit = tokio::time::sleep(call.limit.unwrap_or(LIMIT));
    let done = crate::bounded_command::run_watched(
        command,
        call.stdin,
        limit,
        // One byte over the limit tells a full answer from a cut one.
        OUTPUT_BYTES + 1,
        call.seen.clone(),
    )
    .await
    .map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => format!("Command not found: {label}"),
        _ => format!("Failed to run {}: {error}", line()),
    })?;
    let stderr = done.stderr.trim();
    let detail = match stderr.is_empty() {
        true => String::new(),
        false => format!(" {stderr}"),
    };
    if done.stopped {
        return Err(format!("{} timed out.{detail}", line()));
    }
    let ok = done.code == Some(0);
    if !ok && !call.allow_failure {
        let code = done.code.map_or("null".to_owned(), |code| code.to_string());
        return Err(format!(
            "{} failed (code={code}, signal=null).{detail}",
            line()
        ));
    }
    let mut stdout = done.stdout;
    let truncated = stdout.len() > OUTPUT_BYTES;
    if truncated && !call.truncate {
        return Err(format!(
            "{} exceeded stdout buffer limit ({OUTPUT_BYTES} bytes).",
            line()
        ));
    }
    if truncated {
        let mut end = OUTPUT_BYTES;
        while !stdout.is_char_boundary(end) {
            end -= 1;
        }
        stdout.truncate(end);
    }
    Ok(Done {
        ok,
        code: done.code,
        stdout,
        stderr: done.stderr,
        truncated,
    })
}

/// Runs git in a project. It never waits for a password.
pub(super) async fn git(call: Call<'_>) -> Result<Done, GhError> {
    let mut command = no_window_cmd("git");
    command
        .args(["-c", "core.longpaths=true"])
        .env("GIT_TERMINAL_PROMPT", "0");
    Box::pin(run(command, "git", &call))
        .await
        .map_err(|message| GhError::of_run(&message))
}

pub(super) struct Cli {
    pub program: PathBuf,
    slots: Semaphore,
    paused_until: AtomicI64,
    /// Turned off once GitHub rejects the stack fields, so later inbox reads skip them.
    stacks: AtomicBool,
}

impl Default for Cli {
    fn default() -> Self {
        Self {
            program: "gh".into(),
            slots: Semaphore::new(READ_SLOTS),
            paused_until: AtomicI64::new(0),
            stacks: AtomicBool::new(true),
        }
    }
}

pub(super) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl Cli {
    fn note(&self, error: &GhError) {
        if error.reason == Reason::RateLimited {
            self.paused_until
                .fetch_max(now_ms() + RATE_LIMIT_PAUSE_MS, Ordering::Relaxed);
        }
    }

    fn check_pause(&self) -> Result<(), GhError> {
        if self.paused_until.load(Ordering::Relaxed) <= now_ms() {
            return Ok(());
        }
        Err(GhError {
            operation: "withRead",
            detail: RATE_LIMITED.into(),
            reason: Reason::RateLimited,
        })
    }

    /// Runs a background read in a shared slot. It fails at once while GitHub refuses reads:
    /// asking again would only prolong the block.
    pub async fn read<T>(
        &self,
        load: impl Future<Output = Result<T, GhError>>,
    ) -> Result<T, GhError> {
        self.check_pause()?;
        let _slot = self.slots.acquire().await;
        // A read queued before the limit was hit must not run after it.
        self.check_pause()?;
        let done = load.await;
        if let Err(error) = &done {
            self.note(error);
        }
        done
    }

    pub async fn run(&self, call: Call<'_>) -> Result<Done, GhError> {
        let mut command = no_window_cmd(&self.program);
        // Only github.com remotes are listed, so GH_HOST must not send a command elsewhere.
        command.env("GH_HOST", HOST);
        Box::pin(run(command, "gh", &call))
            .await
            .map_err(|message| {
                let error = match message == "Command not found: gh" {
                    true => GhError {
                        operation: "execute",
                        detail: "GitHub CLI (`gh`) is required but not available on PATH.".into(),
                        reason: Reason::NotInstalled,
                    },
                    false => GhError::of_run(&message),
                };
                self.note(&error);
                error
            })
    }

    /// Asks GitHub's GraphQL API; `vars` are the `-f`/`-F` arguments.
    pub async fn graphql(
        &self,
        cwd: &str,
        query: &str,
        vars: &[&str],
        allow_failure: bool,
    ) -> Result<Done, GhError> {
        let query = format!("query={query}");
        let mut args = vec!["api", "graphql", "--hostname", HOST, "-f", &query];
        args.extend_from_slice(vars);
        self.run(Call {
            cwd,
            args: &args,
            allow_failure,
            ..Default::default()
        })
        .await
    }

    /// Runs an inbox query with the stack fields, and once more without them when this GitHub
    /// does not have them.
    pub async fn with_stacks<T, F: Future<Output = Result<T, GhError>>>(
        &self,
        ask: impl Fn(bool) -> F,
    ) -> Result<T, GhError> {
        if !self.stacks() {
            return ask(false).await;
        }
        match ask(true).await {
            Err(error) if rejects_stacks(&error.detail) => {
                self.stacks.store(false, Ordering::Relaxed);
                ask(false).await
            }
            done => done,
        }
    }

    pub fn stacks(&self) -> bool {
        self.stacks.load(Ordering::Relaxed)
    }
}

fn rejects_stacks(detail: &str) -> bool {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| {
            regex::Regex::new(
                r"(?i)\b(stackEntry|stack)\b[^\n]*doesn't exist|doesn't exist on type[^\n]*\b(stackEntry|stack)\b",
            )
            .expect("the pattern is valid")
        })
        .is_match(detail)
}

/// Reads a JSON answer; `invalid` says what it should have been.
pub(super) fn parse(
    operation: &'static str,
    invalid: &str,
    answer: &str,
) -> Result<Value, GhError> {
    serde_json::from_str(answer.trim())
        .map_err(|error| GhError::other(operation, format!("{invalid}: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_say_what_to_do() {
        let reason = |message: &str| GhError::of_run(message).reason;
        assert_eq!(
            reason("gh api failed (code=1, signal=null). HTTP 401: Bad credentials"),
            Reason::NotAuthenticated
        );
        assert_eq!(
            reason("gh: API rate limit exceeded for user"),
            Reason::RateLimited
        );
        assert_eq!(
            reason("gh api graphql -f query=query { rateLimit { cost } } failed. HTTP 502"),
            Reason::Other
        );
        assert!(rejects_stacks(
            "Field 'stack' doesn't exist on type 'PullRequest'"
        ));
        assert!(!rejects_stacks(
            "Field 'labels' doesn't exist on type 'Issue'"
        ));
    }

    #[tokio::test]
    async fn reads_stop_while_github_refuses_them() {
        let cli = Cli::default();
        let limited = GhError::of_run("HTTP 429");
        let refused = cli.read(async { Err::<(), _>(limited) }).await;
        assert_eq!(refused.unwrap_err().reason, Reason::RateLimited);
        let next = cli.read(async { Ok(()) }).await.unwrap_err();
        assert_eq!(next.operation, "withRead");
    }
}
