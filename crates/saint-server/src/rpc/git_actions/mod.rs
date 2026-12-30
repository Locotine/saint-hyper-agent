//! `git.runStackedAction`: branch, commit, push and open a pull request as one action.
//!
//! A client that can reconnect starts the action as `recoverable`. The action then outlives
//! its connection, and asking again with `resume` only watches it: git never runs twice.
pub(super) mod checkout;
mod content;
mod git;
pub(crate) mod new_worktree;
mod pull_request;
mod pull_request_thread;
mod thread_handoff;
#[cfg(all(test, unix))]
mod tests;

use super::server_and_provider::load_settings;
use crate::{
    rpc_ws::{encode_chunk, encode_exit_err, encode_exit_ok, RpcError},
    AppState,
};
pub(super) use content::limit;
use content::{Commit, Writing};
use git::Git;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::Duration,
};
use tokio::sync::{broadcast, mpsc};

pub(super) use pull_request_thread::prepare as prepare_pull_request_thread;
pub(super) use thread_handoff::{
    recover as recover_handoff, run as handoff_thread, Journal as HandoffJournal, Recovered,
    Request as ThreadHandoff,
};

const FINISHED_ACTIONS: usize = 256;
const EXAMPLES_LIMIT: Duration = Duration::from_secs(3);

/// Why a step stopped: the text shown to the user and the error a client can inspect.
#[derive(Debug)]
struct Failure {
    message: String,
    error: Value,
}

impl Failure {
    fn manager(operation: &str, detail: &str) -> Self {
        Self {
            message: format!("Git manager failed in {operation}: {detail}"),
            error: json!({"_tag":"GitManagerError","operation":operation,"detail":detail}),
        }
    }
}

// ---------------------------------------------------------------------------
// Watching an action
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Update {
    Event(Value),
    Done(Result<(), RpcError>),
}

#[derive(Default)]
struct Progress {
    /// The events a late watcher needs to draw the current state.
    current: Vec<Value>,
    outcome: Option<Result<(), RpcError>>,
}

struct Action {
    /// What was asked, so a reused id cannot answer for another request.
    request: Value,
    progress: Mutex<Progress>,
    updates: broadcast::Sender<Update>,
}

impl Action {
    fn publish(&self, event: Value) {
        let mut progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        let is = |event: &Value, kinds: &[&str]| kinds.iter().any(|kind| event["kind"] == *kind);
        progress
            .current
            .retain(|shown| match event["kind"].as_str() {
                Some("action_started" | "action_finished" | "action_failed") => false,
                Some("phase_started") => is(shown, &["action_started"]),
                Some("hook_output") => !is(shown, &["hook_output"]),
                _ => is(shown, &["action_started", "phase_started"]),
            });
        progress.current.push(event.clone());
        let _ = self.updates.send(Update::Event(event));
    }

    fn finish(&self, outcome: Result<(), RpcError>) {
        let mut progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        progress.outcome = Some(outcome.clone());
        let _ = self.updates.send(Update::Done(outcome));
    }

    async fn watch(&self, request_id: &str, out_tx: &mpsc::Sender<String>) {
        let (shown, outcome, mut updates) = {
            let progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
            (
                progress.current.clone(),
                progress.outcome.clone(),
                self.updates.subscribe(),
            )
        };
        for event in shown {
            let _ = out_tx.send(encode_chunk(request_id, event)).await;
        }
        if let Some(outcome) = outcome {
            return exit(request_id, out_tx, outcome).await;
        }
        loop {
            match updates.recv().await {
                Ok(Update::Event(event)) => {
                    if out_tx.send(encode_chunk(request_id, event)).await.is_err() {
                        return;
                    }
                }
                Ok(Update::Done(outcome)) => return exit(request_id, out_tx, outcome).await,
                // Skipped lines of hook output; what follows still says where the action is.
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => {
                    let lost = Err(RpcError::new("The Git action stopped without a result."));
                    return exit(request_id, out_tx, lost).await;
                }
            }
        }
    }
}

async fn exit(request_id: &str, out_tx: &mpsc::Sender<String>, outcome: Result<(), RpcError>) {
    let message = match outcome {
        Ok(()) => encode_exit_ok(request_id, Value::Null),
        Err(error) => encode_exit_err(request_id, &error),
    };
    let _ = out_tx.send(message).await;
}

type ActionKey = (Option<String>, String);

#[derive(Default)]
struct Actions {
    known: HashMap<ActionKey, Arc<Action>>,
    finished: VecDeque<ActionKey>,
}

fn actions() -> &'static Mutex<Actions> {
    static ACTIONS: OnceLock<Mutex<Actions>> = OnceLock::new();
    ACTIONS.get_or_init(Mutex::default)
}

enum Publisher {
    Watched(Arc<Action>),
    Direct {
        request_id: String,
        out_tx: mpsc::Sender<String>,
        base: Value,
    },
}

impl Publisher {
    async fn emit(&self, mut event: Value) {
        let base = match self {
            Self::Watched(action) => &action.request,
            Self::Direct { base, .. } => base,
        };
        for key in ["actionId", "cwd", "action"] {
            event[key] = base[key].clone();
        }
        match self {
            Self::Watched(action) => action.publish(event),
            Self::Direct {
                request_id, out_tx, ..
            } => {
                let _ = out_tx.send(encode_chunk(request_id, event)).await;
            }
        }
    }
}

pub(super) async fn stream(
    state: Arc<AppState>,
    mut payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
    scope: Option<String>,
) {
    let named = |key: &str| {
        payload[key]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty())
    };
    let known = matches!(
        payload["action"].as_str(),
        Some("commit" | "push" | "create_pr" | "commit_push" | "commit_push_pr")
    );
    if !named("actionId") || !named("cwd") || !known {
        let error = "Missing or invalid field: actionId, cwd and action are required.";
        let error = RpcError::with_code(error, "INVALID_INPUT");
        return exit(&request_id, &out_tx, Err(error)).await;
    }
    let mut flag = |key: &str| {
        let fields = payload.as_object_mut();
        fields.and_then(|fields| fields.remove(key)) == Some(json!(true))
    };
    let (resume, recoverable) = (flag("resume"), flag("recoverable"));
    if !resume && !recoverable {
        // This client cannot ask again, so its action ends with its request.
        let publisher = Publisher::Direct {
            request_id: request_id.clone(),
            out_tx: out_tx.clone(),
            base: payload.clone(),
        };
        let outcome = perform(&state, &payload, scope.as_deref(), &publisher).await;
        return exit(&request_id, &out_tx, outcome).await;
    }
    let key = (
        scope.clone(),
        payload["actionId"].as_str().unwrap_or_default().to_owned(),
    );
    let found = {
        let mut actions = actions().lock().unwrap_or_else(PoisonError::into_inner);
        match actions.known.get(&key) {
            Some(action) if action.request != payload => {
                Err("Git action ID was reused with different inputs.")
            }
            Some(action) => Ok((action.clone(), false)),
            None if resume => Err("The Git action result is unavailable. The server may have restarted or the request may not have arrived. Check the repository status before trying again."),
            None => {
                let action = Arc::new(Action {
                    request: payload.clone(),
                    progress: Mutex::default(),
                    updates: broadcast::channel(256).0,
                });
                actions.known.insert(key.clone(), action.clone());
                Ok((action, true))
            }
        }
    };
    let (action, new) = match found {
        Ok(found) => found,
        Err(message) => return exit(&request_id, &out_tx, Err(RpcError::new(message))).await,
    };
    if new {
        let action = action.clone();
        tokio::spawn(async move {
            let publisher = Publisher::Watched(action.clone());
            let outcome = perform(&state, &payload, scope.as_deref(), &publisher).await;
            action.finish(outcome);
            let mut actions = actions().lock().unwrap_or_else(PoisonError::into_inner);
            actions.finished.push_back(key);
            if actions.finished.len() > FINISHED_ACTIONS {
                if let Some(oldest) = actions.finished.pop_front() {
                    actions.known.remove(&oldest);
                }
            }
        });
    }
    action.watch(&request_id, &out_tx).await;
}

// ---------------------------------------------------------------------------
// Doing it
// ---------------------------------------------------------------------------

/// One action at a time per repository, shared by its worktrees.
async fn lock_repository(git: &Git<'_>) -> tokio::sync::OwnedMutexGuard<()> {
    let folder = git
        .ask(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .await;
    let folder = PathBuf::from(folder.unwrap_or_else(|| git.cwd.to_owned()));
    crate::path_lock::lock_path(folder.canonicalize().unwrap_or(folder)).await
}

async fn perform(
    state: &AppState,
    payload: &Value,
    scope: Option<&str>,
    publisher: &Publisher,
) -> Result<(), RpcError> {
    let env = state.gitlab_auth.child_env_for_scope(scope).await;
    let git = Git {
        cwd: payload["cwd"].as_str().unwrap_or_default(),
        env: &env,
    };
    let _one_at_a_time = lock_repository(&git).await;
    let mut run = Run {
        state,
        payload,
        git,
        publisher,
        phase: None,
    };
    match run.all().await {
        Ok(result) => {
            publisher
                .emit(json!({"kind":"action_finished","result":result}))
                .await;
            Ok(())
        }
        Err(failure) => {
            if run.phase == Some("push") {
                state
                    .gitlab_auth
                    .mark_expired_if_needed(scope, &failure.message);
            }
            let event = json!({"kind":"action_failed","phase":run.phase,"message":failure.message});
            publisher.emit(event).await;
            let cause = json!({"_id":"Cause","failures":[{"_tag":"Fail","error":failure.error}]});
            Err(RpcError::new("Git action failed").with_extra_field("cause", cause))
        }
    }
}

struct Status {
    branch: Option<String>,
    /// `None` too when the tracked branch no longer exists.
    upstream: Option<String>,
    ahead: u32,
    behind: u32,
    dirty: bool,
}

async fn status(git: &Git<'_>) -> Result<Status, Failure> {
    let cwd = PathBuf::from(git.cwd);
    let read = tokio::task::spawn_blocking(move || saint_git::git_workspace_status(&cwd)).await;
    let detail = match read {
        Ok(Ok(status)) => {
            let upstream = match status.upstream {
                Some(name) if git.commit_exists(&format!("refs/remotes/{name}")).await => {
                    Some(name)
                }
                // A branch can also track a local one.
                Some(name) if git.commit_exists(&format!("refs/heads/{name}")).await => Some(name),
                _ => None,
            };
            return Ok(Status {
                branch: status.branch,
                upstream,
                ahead: status.ahead,
                behind: status.behind,
                dirty: !status.entries.is_empty(),
            });
        }
        Ok(Err(saint_git::GitError::CommandFailed { stderr, .. })) => stderr,
        Ok(Err(error)) => error.to_string(),
        Err(error) => error.to_string(),
    };
    Err(git.failure("readActionStatus", saint_git::STATUS_ARGS, &detail))
}

struct Run<'a> {
    state: &'a AppState,
    payload: &'a Value,
    git: Git<'a>,
    publisher: &'a Publisher,
    phase: Option<&'static str>,
}

/// What is about to be committed.
struct Staged {
    summary: String,
    patch: String,
}

impl Run<'_> {
    async fn start(&mut self, phase: &'static str, label: &str) {
        self.phase = Some(phase);
        let event = json!({"kind":"phase_started","phase":phase,"label":label});
        self.publisher.emit(event).await;
    }

    async fn all(&mut self) -> Result<Value, Failure> {
        // A failed status read stops the action before any phase can change the checkout.
        let before = status(&self.git).await?;
        let payload = self.payload;
        let asked = |key: &str| payload[key] == true;
        let action = payload["action"].as_str().unwrap_or_default();
        let on_branch = asked("featureBranch");
        let commits = matches!(action, "commit" | "commit_push" | "commit_push_pr");
        let opens = matches!(action, "create_pr" | "commit_push_pr");
        let pushes = matches!(action, "push" | "commit_push" | "commit_push_pr")
            || (opens && (on_branch || before.upstream.is_none() || before.ahead > 0));
        let phases = [
            ("branch", on_branch),
            ("commit", commits),
            ("push", pushes),
            ("pr", opens),
        ];
        let phases: Vec<&str> = phases
            .iter()
            .filter(|(_, on)| *on)
            .map(|(name, _)| *name)
            .collect();
        self.publisher
            .emit(json!({"kind":"action_started","phases":phases}))
            .await;

        let refuse = |detail: &str| Err(Failure::manager("runStackedAction", detail));
        if before.dirty && !asked("allowDirtyWorkingTree") {
            match action {
                "push" => return refuse("Commit or stash local changes before pushing."),
                "create_pr" => return refuse("Commit local changes before creating a PR."),
                _ => {}
            }
        }
        if !on_branch && before.branch.is_none() && pushes {
            return refuse("Cannot push from detached HEAD.");
        }
        if !on_branch && before.branch.is_none() && opens {
            return refuse("Cannot create a pull request from detached HEAD.");
        }
        let restore = if on_branch && !commits {
            self.restore_ref(&before).await?
        } else {
            None
        };

        let typed = payload["commitMessage"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let title = payload["prTitle"]
            .as_str()
            .map(str::trim)
            .filter(|text| opens && !text.is_empty());
        let typed = typed.or(title).and_then(content::typed_commit);
        let writing = self.writing(commits && typed.is_none(), opens).await;
        let mut branch = before.branch.clone();
        let mut prepared = None;
        let mut branch_step = json!({"status":"skipped_not_requested"});
        if on_branch {
            self.start("branch", "Preparing feature branch...").await;
            let current = before.branch.as_deref();
            if commits {
                prepared = self
                    .describe(current, typed.as_ref(), &writing, true)
                    .await?;
                if prepared.is_none() {
                    let detail =
                        "Cannot create a feature branch because there are no changes to commit.";
                    return Err(Failure::manager("runFeatureBranchStep", detail));
                }
            }
            let name = self
                .create_branch(current, prepared.as_ref(), restore.as_deref())
                .await?;
            branch_step = json!({"status":"created","name":name});
            branch = Some(name);
        }
        let mut commit_step = json!({"status":"skipped_not_requested"});
        if commits {
            self.phase = Some("commit");
            if prepared.is_none() {
                if typed.is_none() {
                    self.start("commit", "Generating commit message...").await;
                }
                prepared = self
                    .describe(branch.as_deref(), typed.as_ref(), &writing, false)
                    .await?;
            }
            commit_step = match prepared {
                Some(commit) => {
                    self.start("commit", "Committing...").await;
                    let made = self
                        .git
                        .commit(&commit.subject, &commit.body, self.publisher)
                        .await?;
                    json!({"status":"created","commitSha":made,"subject":commit.subject})
                }
                None => json!({"status":"skipped_no_changes"}),
            };
        }
        let mut push_step = json!({"status":"skipped_not_requested"});
        if pushes {
            self.start("push", "Pushing...").await;
            push_step = self.push().await?;
        }
        let mut pr_step = json!({"status":"skipped_not_requested"});
        if opens {
            self.start("pr", "Creating PR...").await;
            pr_step = self.pull_request(&writing).await?;
        }
        Ok(json!({
            "action": action, "branch": branch_step, "commit": commit_step, "push": push_step, "pr": pr_step,
        }))
    }

    async fn writing(&self, commit: bool, pull_request: bool) -> Writing {
        let settings = load_settings(self.state);
        let text = |key: &str| settings[key].as_str().unwrap_or_default().to_owned();
        let mut writing = Writing {
            style: text("sourceControlWritingStyle"),
            instructions: text("sourceControlCustomInstructions"),
            ..Writing::default()
        };
        let generates = commit
            || (pull_request
                && !(self.payload["prTitle"].is_string() && self.payload["prBody"].is_string()));
        if generates && !matches!(writing.style.as_str(), "conventional" | "custom") {
            let args = [
                "pr", "list", "--state", "all", "--limit", "10", "--json", "title",
            ];
            let (subjects, titles) = tokio::join!(
                self.git.ask(&["log", "--no-show-signature", "-10", "--format=%s"]),
                pull_request::gh(&self.git, &args, EXAMPLES_LIMIT),
            );
            writing.commit_subjects = subjects
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect();
            let titles: Vec<Value> =
                serde_json::from_str(&titles.unwrap_or_default()).unwrap_or_default();
            writing.pull_request_titles = titles
                .iter()
                .filter_map(|row| row["title"].as_str().map(str::to_owned))
                .collect();
        }
        writing
    }

    async fn write(&self, operation: &str, field: &str, prompt: &str) -> Result<Value, Failure> {
        let made = super::text_generation::write(self.state, self.payload, field, prompt).await;
        made.map_err(|error| Failure {
            message: format!("Text generation failed in {operation}: {}", error.message),
            error: json!({"_tag":"TextGenerationError","operation":operation,"detail":error.message}),
        })
    }

    async fn stage(&self) -> Result<Option<Staged>, Failure> {
        let operation = "prepareCommitContext.add";
        let paths: Vec<&str> = self.payload["filePaths"]
            .as_array()
            .map(|paths| paths.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
                // A project inside a larger repository commits its own folder, which is all it shows.
        let folder = self
            .git
            .run("prepareCommitContext.folder", &["rev-parse", "--show-prefix"])
            .await?;
        let inside = !folder.trim().is_empty();
        if paths.is_empty() && inside {
            let _ = self.git.run("prepareCommitContext.reset", &["reset"]).await;
            self.git.run(operation, &["add", "-A", "--", "."]).await?;
        } else if paths.is_empty() {
            self.git.run(operation, &["add", "-A"]).await?;
        } else {
            let failed = |detail: &str| self.git.failure(operation, &["add", "-A"], detail);
            if paths.iter().any(|path| path.contains('\0')) {
                return Err(failed("Selected file paths cannot contain NUL characters."));
            }
            // Files staged earlier but not selected stay out of this commit. A repository
            // without a commit yet has nothing to reset to.
            let _ = self.git.run("prepareCommitContext.reset", &["reset"]).await;
            let scratch =
                super::Scratch::create("git-paths").map_err(|error| failed(&error.to_string()))?;
            let list = scratch.0.join("paths");
            std::fs::write(&list, paths.join("\0")).map_err(|error| failed(&error.to_string()))?;
            let from = format!("--pathspec-from-file={}", list.display());
            self.git
                .run(operation, &[
                        "--literal-pathspecs",
                        "add",
                        "-A",
                        &from,
                        "--pathspec-file-nul",
                    ])
                .await?;
        }
        let args = ["diff", "--cached", "--name-status"];
        let summary = self
            .git
            .run("prepareCommitContext.stagedSummary", &args)
            .await?;
        if summary.trim().is_empty() {
            return Ok(None);
        }
        // Only a preview for the message; everything staged is committed.
        let args = [
            "diff",
            "--cached",
            "--patch",
            "--minimal",
            "--no-ext-diff",
            "--no-textconv",
        ];
        let patch = self
            .git
            .read("prepareCommitContext.stagedPatch", &args, 256 * 1024)
            .await?;
        Ok(Some(Staged {
            summary: summary.trim().to_owned(),
            patch,
        }))
    }

    /// Stages the changes and words their commit; `None` when there is nothing to commit.
    async fn describe(
        &self,
        branch: Option<&str>,
        typed: Option<&Commit>,
        writing: &Writing,
        with_branch: bool,
    ) -> Result<Option<Commit>, Failure> {
        let Some(staged) = self.stage().await? else {
            return Ok(None);
        };
        if let Some(typed) = typed {
            return Ok(Some(typed.clone()));
        }
        let prompt =
            content::commit_prompt(writing, branch, &staged.summary, &staged.patch, with_branch);
        let field = if with_branch {
            "commitAndBranch"
        } else {
            "commit"
        };
        Ok(Some(
            match self.write("generateCommitMessage", field, &prompt).await {
                Ok(answer) => content::generated_commit(&answer),
                Err(error) => {
                    tracing::warn!(error = %error.message, "Naming the commit after its files instead");
                    content::fallback_commit(&staged.summary)
                }
            },
        ))
    }

    async fn create_branch(
        &self,
        current: Option<&str>,
        commit: Option<&Commit>,
        restore: Option<&str>,
    ) -> Result<String, Failure> {
        let names = ["for-each-ref", "--format=%(refname:short)", "refs/heads"];
        let names = self.git.run("listLocalBranchNames", &names).await?;
        let names: Vec<String> = names.lines().map(str::to_owned).collect();
        let preferred = match commit {
            Some(commit) => commit
                .branch
                .clone()
                .unwrap_or_else(|| commit.subject.clone()),
            None => match self.git.ask(&["log", "--no-show-signature", "-1", "--format=%s"]).await {
                Some(subject) => subject,
                None => format!("{}-update", current.unwrap_or("feature")),
            },
        };
        let name = content::free_feature_branch(&names, &preferred);
        self.git
            .run("createBranch", &["checkout", "-b", &name, "--no-track"])
            .await?;
        if let (Some(current), Some(restore)) = (current, restore) {
            // The commits moved to the new branch; the old one goes back to what is published.
            self.git
                .run(
                    "restoreOriginalBranch",
                    &["branch", "--force", current, restore],
                )
                .await?;
        }
        Ok(name)
    }

    /// Where a branch returns to once its unpublished commits move to a feature branch.
    async fn restore_ref(&self, before: &Status) -> Result<Option<String>, Failure> {
        let Some(branch) = &before.branch else {
            return Ok(None);
        };
        if before.upstream.is_some() {
            return Ok(before.upstream.clone());
        }
        let refuse =
            |detail: String| Err(Failure::manager("resolveCommittedHeadRestoreRef", &detail));
        let remotes = self.git.ask(&["remote"]).await.unwrap_or_default();
        let remotes: Vec<&str> = remotes.lines().map(str::trim).collect();
        if remotes.len() > 1 {
            return refuse(format!("Cannot move committed work to a feature branch because '{branch}' has no upstream and this repository has multiple remotes. Push the branch first or configure its upstream before retrying."));
        }
        if let [remote] = remotes[..] {
            let published = format!("{remote}/{branch}");
            if self
                .git
                .commit_exists(&format!("refs/remotes/{published}"))
                .await
            {
                let refspec = format!("+refs/heads/{branch}:refs/remotes/{published}");
                let args = ["fetch", "--quiet", "--no-tags", remote, &refspec];
                self.git.run("refreshRemoteBranch", &args).await?;
                return Ok(Some(published));
            }
        }
        refuse(format!("Cannot move committed work to a feature branch because '{branch}' has no upstream or matching remote branch to restore."))
    }

    async fn push_remote(&self, branch: &str) -> Option<String> {
        for key in [
            format!("branch.{branch}.pushRemote"),
            "remote.pushDefault".to_owned(),
        ] {
            if let Some(remote) = self.git.config(&key).await {
                return Some(remote);
            }
        }
        let remotes = self.git.ask(&["remote"]).await?;
        let origin = remotes.lines().find(|remote| *remote == "origin");
        origin.or_else(|| remotes.lines().next()).map(str::to_owned)
    }

    async fn default_branch(&self, remote: &str) -> Option<String> {
        let head = format!("refs/remotes/{remote}/HEAD");
        let target = self.git.ask(&["symbolic-ref", "--quiet", &head]).await?;
        target
            .strip_prefix(&format!("refs/remotes/{remote}/"))
            .map(str::to_owned)
    }

    /// Whether an unpublished branch has nothing its base branch lacks.
    async fn adds_nothing(&self, branch: &str, remote: &str) -> bool {
        let mut bases = Vec::new();
        bases.extend(
            self.git
                .config(&format!("branch.{branch}.gh-merge-base"))
                .await,
        );
        bases.extend(self.default_branch(remote).await);
        bases.extend(["main", "master"].map(str::to_owned));
        for base in bases.iter().filter(|base| *base != branch) {
            if let Some(base) = pull_request::newest_ref(&self.git, base, remote).await {
                let new = format!("{base}..HEAD");
                return self
                    .git
                    .ask(&["rev-list", "--count", &new])
                    .await
                    .as_deref()
                    == Some("0");
            }
        }
        false
    }

    async fn push(&self) -> Result<Value, Failure> {
        let git = &self.git;
        let now = status(git).await?;
        let Some(branch) = now.branch else {
            return Err(git.failure(
                "pushCurrentBranch",
                &["push"],
                "Cannot push from detached HEAD.",
            ));
        };
        let Some(upstream) = now.upstream else {
            let Some(remote) = self.push_remote(&branch).await else {
                let detail = "Cannot push because no git remote is configured for this repository.";
                return Err(git.failure("pushCurrentBranch", &["push"], detail));
            };
            let published = format!("{remote}/{branch}");
            if git
                .commit_exists(&format!("refs/remotes/{published}"))
                .await
                && self.adds_nothing(&branch, &remote).await
            {
                return Ok(json!({"status":"skipped_up_to_date","branch":branch}));
            }
            git.run(
                "pushCurrentBranch.pushWithUpstream",
                &["push", "-u", &remote, &branch],
            )
            .await?;
            return Ok(
                json!({"status":"pushed","branch":branch,"upstreamBranch":published,"setUpstream":true}),
            );
        };
        if now.ahead == 0 && now.behind == 0 {
            return Ok(
                json!({"status":"skipped_up_to_date","branch":branch,"upstreamBranch":upstream}),
            );
        }
        let remote = git.config(&format!("branch.{branch}.remote")).await;
        let tracked = remote
            .as_deref()
            .and_then(|remote| Some((remote, upstream.strip_prefix(remote)?.strip_prefix('/')?)));
        match tracked {
            // `git checkout -b topic origin/main` tracks main without meaning to push to it.
            // Git's own `push.default` decides there.
            Some((remote, target))
                if target == branch
                    || self.default_branch(remote).await.as_deref() != Some(target) =>
            {
                let target = format!("HEAD:{target}");
                git.run("pushCurrentBranch.pushUpstream", &["push", remote, &target])
                    .await?;
            }
            _ => {
                git.run("pushCurrentBranch.push", &["push"]).await?;
            }
        }
        Ok(json!({"status":"pushed","branch":branch,"upstreamBranch":upstream,"setUpstream":false}))
    }
}
