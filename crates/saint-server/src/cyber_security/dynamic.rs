//! The dynamic scan (TypeScript `cyberSecurity/scanners/dynamicTarget.ts` and `dynamicRun.ts`):
//! starts the project's own dev server when none is running, finds the localhost port it opened,
//! and lets the scanner attack that one port. Nothing but this machine can be a target.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use super::registry::{LocalTarget, Scanner};
use super::runner::{self, Host, Job, Outcome};
use crate::local_servers::{listeners_of_tree, Listener};
use crate::rpc::project_scripts;
use crate::rpc::projects_and_git;
use crate::AppState;

const START_TIMEOUT: Duration = Duration::from_secs(90);

/// The person's confirmation to attack their own running app for this one run. It names a package
/// script; the command itself is always looked up in the project.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Request {
    package_path: String,
    script: String,
}

/// Where a listener can be reached on this machine; empty for one bound to a LAN address only.
fn local_targets(listener: &Listener) -> Vec<LocalTarget> {
    let host = listener.host.trim_matches(['[', ']']).to_lowercase();
    let families: &[bool] = match host.as_str() {
        "127.0.0.1" | "0.0.0.0" => &[false],
        "::1" => &[true],
        "localhost" | "::" | "*" => &[false, true],
        _ => &[],
    };
    families
        .iter()
        .map(|ipv6| LocalTarget {
            port: listener.port,
            ipv6: *ipv6,
        })
        .collect()
}

/// Any HTTP answer counts: a 404 still means the app is up.
async fn answers(client: &reqwest::Client, target: &LocalTarget) -> bool {
    client.get(target.url()).send().await.is_ok()
}

async fn tracked(state: &AppState, project_id: &str) -> Option<Value> {
    projects_and_git::list_dev_servers_values(state, None)
        .await
        .into_iter()
        .find(|server| server["projectId"] == project_id)
}

/// Waits for the project's dev server to answer HTTP on a localhost port.
async fn wait_for_app(state: &AppState, project_id: &str) -> Result<LocalTarget, Outcome> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|error| Outcome::failed(error.to_string()))?;
    let deadline = Instant::now() + START_TIMEOUT;
    let mut listening = false;
    let mut local = false;
    loop {
        let Some(server) = tracked(state, project_id).await else {
            return Err(Outcome::failed("The dev server exited before it listened."));
        };
        let pid = server["pid"].as_u64().and_then(|pid| pid.try_into().ok());
        let listeners = match pid {
            Some(pid) => listeners_of_tree(pid).await,
            None => Vec::new(),
        };
        listening |= !listeners.is_empty();
        for target in listeners.iter().flat_map(local_targets) {
            local = true;
            if answers(&client, &target).await {
                return Ok(target);
            }
        }
        if Instant::now() >= deadline {
            return Err(if local {
                Outcome::failed("The app did not answer HTTP in time.")
            } else if listening {
                Outcome::unavailable("The dev server is not listening on a localhost address.")
            } else {
                Outcome::failed("The dev server did not start listening in time.")
            });
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub(super) async fn run(
    state: &Arc<AppState>,
    project_id: &str,
    scanner: &Scanner,
    host: &Host,
    job: &Job<'_>,
    request: &Request,
) -> Outcome {
    // Everything is in place before a dev server starts, so a blocked download never leaves the
    // person's app running for nothing.
    let (templates, binary) = tokio::join!(runner::templates(host), runner::binary(scanner, host));
    let templates = match (templates, binary) {
        (Ok(templates), Ok(_)) => templates,
        (Err(outcome), _) | (_, Err(outcome)) => return outcome,
    };
    let root = job.root.to_path_buf();
    let found = tokio::task::spawn_blocking(move || project_scripts::discover(&root, None))
        .await
        .unwrap_or_default();
    let folder = request.package_path.trim_matches('/');
    let picked = found
        .iter()
        .find(|target| target.relative_path.trim_matches('/') == folder)
        .and_then(|target| {
            let mut scripts = target.scripts.iter();
            let script = scripts.find(|script| script.name == request.script)?;
            Some((target, script))
        });
    let Some((package, script)) = picked else {
        return Outcome::unavailable(format!(
            "The script \"{}\" is not in this project's package scripts.",
            request.script
        ));
    };

    // A server the person already runs is scanned as it is and left running.
    let mut started = None;
    if tracked(state, project_id).await.is_none() {
        let payload = json!({
            "projectId": project_id,
            "command": script.command,
            "cwd": package.cwd,
            "env": { "SAINT_PROJECT_ROOT": job.root },
        });
        match projects_and_git::handle(state.clone(), "projects.runDevServer", payload).await {
            Ok(result) => started = Some(result["server"]["startedAt"].clone()),
            Err(error) => return Outcome::failed(error.message),
        }
    }
    let outcome = match wait_for_app(state, project_id).await {
        Err(outcome) => outcome,
        Ok(target) => {
            let job = Job {
                dynamic: Some((&target, &templates)),
                ..*job
            };
            let mut outcome = runner::run(scanner, host, &job).await;
            let label = if folder.is_empty() {
                script.name.clone()
            } else {
                format!("{folder}: {}", script.name)
            };
            outcome.summary = format!("Scanned {} ({label}); {}", target.url(), outcome.summary);
            outcome
        }
    };
    if let Some(started) = started {
        // Only the server started here, not one the person has put in its place since.
        let current = tracked(state, project_id).await;
        if current.is_some_and(|server| server["startedAt"] == started) {
            let payload = json!({ "projectId": project_id });
            let stopped =
                projects_and_git::handle(state.clone(), "projects.stopDevServer", payload).await;
            if let Err(error) = stopped {
                tracing::warn!(%project_id, message = %error.message, "Could not stop the scanned dev server");
            }
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_of_this_machine_are_targets() {
        let urls = |host: &str| -> Vec<String> {
            let listener = Listener {
                pid: 1,
                command: "node".into(),
                host: host.into(),
                port: 3000,
                family: "tcp",
            };
            local_targets(&listener)
                .iter()
                .map(LocalTarget::url)
                .collect()
        };
        assert_eq!(urls("127.0.0.1"), ["http://127.0.0.1:3000"]);
        assert_eq!(urls("[::1]"), ["http://[::1]:3000"]);
        assert_eq!(urls("*"), ["http://127.0.0.1:3000", "http://[::1]:3000"]);
        for lan in ["192.168.1.4", "10.0.0.2", "example.com", "fe80::1"] {
            assert!(urls(lan).is_empty(), "{lan}");
        }
    }
}
