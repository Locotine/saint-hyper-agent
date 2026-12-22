//! Where an automation's own thread runs (TypeScript `AutomationService`
//! `resolveThreadEnvironment`, `cleanupUnattachedWorktree`, `runWorktreeSetupScript`).
//!
//! A run gets a temporary worktree from the project's HEAD, carrying the checkout's
//! uncommitted changes. It runs in the checkout itself only when the person acknowledged
//! the `local-checkout` risk, and a worktree that never got a thread is removed.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;

use super::flow_gate::{gate_command, kill_gate_tree};
use crate::AppState;

/// TypeScript `WORKTREE_SETUP_TIMEOUT_MS`.
const SETUP_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ThreadEnvironment {
    pub env_mode: &'static str,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    pub associated_ref: Option<String>,
}

impl ThreadEnvironment {
    pub fn local() -> Self {
        Self {
            env_mode: "local",
            branch: None,
            worktree_path: None,
            associated_ref: None,
        }
    }

    /// Fills the workspace fields of a `thread.create` command.
    pub fn apply(&self, command: &mut Value) {
        command["envMode"] = json!(self.env_mode);
        command["branch"] = json!(self.branch);
        command["worktreePath"] = json!(self.worktree_path);
        command["associatedWorktreePath"] = json!(self.worktree_path);
        command["associatedWorktreeBranch"] = json!(self.branch);
        command["associatedWorktreeRef"] = json!(self.associated_ref);
    }
}

/// TypeScript `buildTemporaryWorktreeBranchName`.
fn temporary_branch_name() -> String {
    let token: String = Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(8)
        .collect();
    format!("saint/{token}")
}

fn acknowledged_local_checkout(definition: &Value) -> bool {
    definition["acknowledgedRisks"]
        .as_array()
        .is_some_and(|risks| risks.iter().any(|r| r == "local-checkout"))
}

fn local_checkout(definition: &Value, reason: Option<&str>) -> Result<ThreadEnvironment, String> {
    if acknowledged_local_checkout(definition) {
        return Ok(ThreadEnvironment::local());
    }
    Err(match reason {
        Some(reason) => format!(
            "Automation local checkout fallback requires an explicit acknowledgement ({reason})."
        ),
        None => {
            "Automation local checkout fallback requires an explicit acknowledgement.".to_string()
        }
    })
}

fn is_git_repository(root: &Path) -> Result<bool, String> {
    if !root.is_dir() {
        return Err(format!(
            "Failed to inspect project Git status: {} is not a directory.",
            root.display()
        ));
    }
    Ok(
        saint_git::run_git_with_env(root, &["rev-parse", "--is-inside-work-tree"], None)
            .is_ok_and(|out| out.trim() == "true"),
    )
}

/// Picks the run's workspace. `before_worktree` runs just before a worktree is created and
/// may stop the run (the run was cancelled in the meantime).
pub(super) async fn resolve(
    state: &AppState,
    definition: &Value,
    project_root: &Path,
    before_worktree: impl FnOnce() -> Result<(), String>,
) -> Result<ThreadEnvironment, String> {
    let mode = definition["worktreeMode"].as_str().unwrap_or("worktree");
    if mode == "local" {
        return local_checkout(definition, None);
    }
    let is_repo = match is_git_repository(project_root) {
        Ok(is_repo) => is_repo,
        Err(err) if mode == "auto" => return local_checkout(definition, Some(&err)),
        Err(err) => return Err(err),
    };
    if !is_repo {
        return if mode == "worktree" {
            Err(
                "Automation requires a Git worktree, but the project is not a Git repository."
                    .to_string(),
            )
        } else {
            local_checkout(definition, Some("project is not a Git repository"))
        };
    }
    before_worktree()?;
    let branch = temporary_branch_name();
    let path = super::super::projects_and_git::default_worktree_path(
        &state.config.worktrees_dir,
        project_root,
        &branch,
    );
    let env = state.gitlab_auth.child_env_for_scope(None).await;
    let root = project_root.to_path_buf();
    let (wt, br) = (path.clone(), branch.clone());
    let created = tokio::task::spawn_blocking(move || {
        let src = root.to_string_lossy().into_owned();
        let commit = super::super::projects_and_git::create_detached_worktree_sync(
            &root,
            &wt,
            "HEAD",
            Some(&br),
            Some(&src),
            false,
            &env,
        )?;
        super::super::projects_and_git::copy_working_tree_changes(&root, Path::new(&wt));
        Ok::<_, String>(commit)
    })
    .await
    .map_err(|err| err.to_string())
    .and_then(|result| result);
    match created {
        Ok(commit) => Ok(ThreadEnvironment {
            env_mode: "worktree",
            branch: Some(branch),
            worktree_path: Some(path),
            associated_ref: Some(commit),
        }),
        Err(err) => {
            let message = format!("Failed to create automation worktree: {err}");
            if mode == "auto" {
                local_checkout(definition, Some(&message))
            } else {
                Err(message)
            }
        }
    }
}

/// Removes a worktree the run made but never attached to a thread, with its temporary
/// branch. Failures are logged; the run already failed for its own reason.
pub(super) async fn cleanup(project_root: &Path, environment: &ThreadEnvironment, reason: &str) {
    let (Some(path), "worktree") = (environment.worktree_path.clone(), environment.env_mode) else {
        return;
    };
    let root = project_root.to_path_buf();
    let branch = environment.branch.clone();
    let reason = reason.to_string();
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(err) = saint_git::git_remove_worktree(&root, &path, true) {
            tracing::warn!(%path, %reason, error = %err, "automation unattached worktree cleanup failed");
            return;
        }
        if let Some(branch) = branch.filter(|b| b.starts_with("saint/")) {
            let _ = saint_git::run_git_with_env(&root, &["branch", "-D", &branch], None);
        }
    })
    .await;
}

/// Runs the project script marked `runOnWorktreeCreate` in a fresh worktree.
pub(crate) async fn run_setup_script(scripts: &Value, cwd: &Path) -> Result<(), String> {
    let Some(command) = scripts.as_array().and_then(|list| {
        list.iter()
            .find(|s| s["runOnWorktreeCreate"] == true)
            .and_then(|s| s["command"].as_str())
    }) else {
        return Ok(());
    };
    let mut cmd = gate_command(command);
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let (mut child, tree) =
        saint_providers::process_tree::spawn(&mut cmd).map_err(|err| err.to_string())?;
    let stderr = child.stderr.take();
    let read_err = tokio::spawn(async move {
        let mut text = String::new();
        if let Some(mut pipe) = stderr {
            use tokio::io::AsyncReadExt;
            let mut buf = Vec::new();
            let _ = (&mut pipe).take(64 * 1024).read_to_end(&mut buf).await;
            text = String::from_utf8_lossy(&buf).trim().to_string();
        }
        text
    });
    let status = match tokio::time::timeout(SETUP_TIMEOUT, child.wait()).await {
        Ok(status) => status.map_err(|err| err.to_string())?,
        Err(_) => {
            kill_gate_tree(&mut child, &tree);
            return Err(format!(
                "Command timed out after {}ms.",
                SETUP_TIMEOUT.as_millis()
            ));
        }
    };
    let stderr = read_err.await.unwrap_or_default();
    if status.success() {
        return Ok(());
    }
    let code = status
        .code()
        .map_or_else(|| "a signal".to_string(), |c| format!("code {c}"));
    Err(if stderr.is_empty() {
        format!("Command exited with {code}.")
    } else {
        format!("Command exited with {code}: {stderr}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition(mode: &str, ack: bool) -> Value {
        json!({
            "worktreeMode": mode,
            "acknowledgedRisks": if ack { json!(["local-checkout"]) } else { json!([]) },
        })
    }

    #[test]
    fn local_checkout_needs_the_acknowledgement() {
        assert_eq!(
            local_checkout(&definition("local", false), None).unwrap_err(),
            "Automation local checkout fallback requires an explicit acknowledgement."
        );
        assert_eq!(
            local_checkout(&definition("auto", false), Some("project is not a Git repository"))
                .unwrap_err(),
            "Automation local checkout fallback requires an explicit acknowledgement (project is not a Git repository)."
        );
        assert_eq!(
            local_checkout(&definition("local", true), None).unwrap(),
            ThreadEnvironment::local()
        );
    }

    #[test]
    fn temporary_branches_use_the_saint_prefix() {
        let name = temporary_branch_name();
        assert!(name.starts_with("saint/"));
        assert_eq!(name.len(), "saint/".len() + 8);
    }

    #[tokio::test]
    async fn setup_script_runs_in_the_worktree_and_reports_failures() {
        if cfg!(windows) {
            return;
        }
        let dir = std::env::temp_dir().join(format!("saint-setup-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ok = json!([{ "command": "touch setup-ran", "runOnWorktreeCreate": true }]);
        run_setup_script(&ok, &dir).await.unwrap();
        assert!(dir.join("setup-ran").exists());
        let none = json!([{ "command": "touch other", "runOnWorktreeCreate": false }]);
        run_setup_script(&none, &dir).await.unwrap();
        assert!(!dir.join("other").exists());
        let bad = json!([{ "command": "echo nope >&2; exit 3", "runOnWorktreeCreate": true }]);
        let err = run_setup_script(&bad, &dir).await.unwrap_err();
        assert_eq!(err, "Command exited with code 3: nope");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
