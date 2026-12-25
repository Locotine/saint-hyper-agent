//! Which provider CLIs are out of date, and updating them (TypeScript `ProviderHealth.ts`,
//! `updateProvider`).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use saint_contracts::ProviderKind;
use saint_providers::generic_cli::resolve_binary_path;
use serde_json::{json, Value};

use super::maintenance::{self, Maintenance, Published, Update};
use super::{requested_binary, versions};
use crate::bounded_command;
use crate::provider_instances;
use crate::provider_runtime::build_spawn_command;
use crate::rpc::orchestration::resolve_configured_binary;
use crate::rpc::server_and_provider::{
    broadcast_provider_statuses, load_settings, provider_statuses_blocking,
    refresh_provider_statuses,
};
use crate::rpc_ws::RpcError;
use crate::AppState;

const LOOKUP_LIMIT: Duration = Duration::from_secs(4);
const LOOKUP_KEEP: Duration = Duration::from_secs(60 * 60);
const UPDATE_LIMIT: Duration = Duration::from_secs(2 * 60);
const ENABLED_POLL: Duration = Duration::from_millis(100);
/// The contract allows this many UTF-16 units.
const MAX_OUTPUT: usize = 10_000;

/// Provider and account id. An id can be reused by an account of another provider.
type Target = (String, String);

#[derive(Default)]
pub(crate) struct Updates {
    /// The newest versions that were looked up, and when. `None` when that failed.
    latest: Mutex<HashMap<Published, (Instant, Option<String>)>>,
    states: Mutex<HashMap<Target, Value>>,
    running: Mutex<HashSet<Target>>,
    locks: Mutex<HashMap<&'static str, Arc<tokio::sync::Mutex<()>>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Updates {
    fn known_latest(&self, published: &Published) -> Option<Option<String>> {
        let latest = lock(&self.latest);
        let (at, version) = latest.get(published)?;
        (at.elapsed() < LOOKUP_KEEP).then(|| version.clone())
    }

    /// Adds what is known about updates to provider statuses.
    pub(crate) fn describe(&self, state: &AppState, settings: &Value, statuses: &mut Value) {
        let checks = settings["enableProviderUpdateChecks"] != false;
        for status in statuses.as_array_mut().into_iter().flatten() {
            let version = status["version"].as_str().map(str::to_string);
            let checked_at = status["checkedAt"].clone();
            status["versionAdvisory"] = match maintained(state, settings, status) {
                Some(maintenance) if checks => {
                    let latest = maintenance.published.as_ref();
                    let latest = latest.and_then(|published| self.known_latest(published));
                    let latest = latest.flatten().filter(|_| version.is_some());
                    advisory(&maintenance, version, latest, checked_at)
                }
                _ => json!({
                    "status": "unknown",
                    "currentVersion": version,
                    "latestVersion": null,
                    "updateCommand": null,
                    "canUpdate": false,
                    "checkedAt": checked_at,
                    "message": null,
                }),
            };
        }
        self.show_states(statuses);
    }

    fn show_states(&self, statuses: &mut Value) {
        let states = lock(&self.states);
        for status in statuses.as_array_mut().into_iter().flatten() {
            let text = |key: &str| status[key].as_str().unwrap_or_default().to_string();
            match states.get(&(text("driver"), text("instanceId"))) {
                Some(update) => status["updateState"] = update.clone(),
                None => {
                    if let Some(status) = status.as_object_mut() {
                        status.remove("updateState");
                    }
                }
            }
        }
    }
}

/// How an account's CLI is updated, when it has one that runs.
fn maintained(state: &AppState, settings: &Value, status: &Value) -> Option<Maintenance> {
    // An external OpenCode server has no CLI here to update.
    let version = status["version"].as_str()?;
    if status["available"] != true {
        return None;
    }
    let provider = status["driver"].as_str()?;
    let instance_id = status["instanceId"].as_str()?;
    let kind: ProviderKind = serde_json::from_value(json!(provider)).ok()?;
    let (found, _) = resolve_configured_binary(state, provider, instance_id)?;
    let requested = requested_binary(settings, kind, instance_id);
    Some(maintenance::of(kind, &requested, &found, Some(version)))
}

fn advisory(
    maintenance: &Maintenance,
    current: Option<String>,
    latest: Option<String>,
    checked_at: Value,
) -> Value {
    let behind = current
        .as_deref()
        .zip(latest.as_deref())
        .map(|(current, latest)| versions::compare(current, latest).is_lt());
    json!({
        "status": match behind {
            Some(true) => "behind_latest",
            Some(false) => "current",
            None => "unknown",
        },
        "currentVersion": current,
        "latestVersion": latest,
        // A CLI that follows its own channel must not look as if an update is waiting.
        "latestVersionKnowable": maintenance.published.is_some() || latest.is_some(),
        "updateCommand": maintenance.update.as_ref().map(|update| update.text()),
        "canUpdate": maintenance.update.is_some(),
        "checkedAt": checked_at,
        "message": (behind == Some(true))
            .then_some("Install the update now or review provider settings."),
    })
}

/// Looks up the newest versions of the installed CLIs that are not known yet.
pub(crate) async fn look_up_latest(state: &AppState, statuses: &Value) {
    let settings = load_settings(state);
    if settings["enableProviderUpdateChecks"] == false {
        return;
    }
    let unknown: HashSet<Published> = statuses
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|status| maintained(state, &settings, status)?.published)
        .filter(|published| state.provider_updates.known_latest(published).is_none())
        .collect();
    let home_dir = &state.config.home_dir;
    let lookups = unknown.into_iter().map(|published| async move {
        let version = look_up(&state.http_client, home_dir, &published).await;
        (published, version)
    });
    let found = futures_util::future::join_all(lookups).await;
    let mut latest = lock(&state.provider_updates.latest);
    latest.extend(found.into_iter().map(|(p, v)| (p, (Instant::now(), v))));
}

async fn look_up(
    client: &reqwest::Client,
    home_dir: &std::path::Path,
    published: &Published,
) -> Option<String> {
    let url = match published {
        Published::ClaudeNative => {
            let channel = maintenance::claude_release_channel(home_dir);
            format!("https://registry.npmjs.org/@anthropic-ai%2Fclaude-code/{channel}")
        }
        Published::Npm(package) => {
            let package = package.replace('/', "%2F");
            format!("https://registry.npmjs.org/{package}/latest")
        }
        Published::HomebrewCask(cask) => format!("https://formulae.brew.sh/api/cask/{cask}.json"),
    };
    let request = client.get(url).header("accept", "application/json");
    let response = request.timeout(LOOKUP_LIMIT).send().await.ok()?;
    let answer: Value = response.error_for_status().ok()?.json().await.ok()?;
    versions::find(answer["version"].as_str()?)
}

struct Running {
    updates: Arc<Updates>,
    target: Target,
}

impl Drop for Running {
    fn drop(&mut self) {
        lock(&self.updates.running).remove(&self.target);
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Records how an update is going, tells every client and returns the statuses.
async fn publish(state: &AppState, target: &Target, update: Value) -> Value {
    lock(&state.provider_updates.states).insert(target.clone(), update);
    let known = || {
        let mut cache = state.provider_statuses_cache.write().ok()?;
        let (_, statuses) = cache.as_mut()?;
        state.provider_updates.show_states(statuses);
        Some(statuses.clone())
    };
    // A CLI being replaced may not answer now, so older statuses are better than new ones.
    let shown = match known() {
        Some(statuses) => statuses,
        // Changed settings drop them.
        None => provider_statuses_blocking(state).await,
    };
    broadcast_provider_statuses(state, &shown);
    shown
}

fn progress(status: &str, started: Option<&str>, finished: Option<&str>, message: &str) -> Value {
    json!({
        "status": status,
        "startedAt": started,
        "finishedAt": finished,
        "message": message,
        "output": null,
    })
}

/// `None` when the account does not exist (any more).
fn enabled(state: &AppState, (provider, instance_id): &Target) -> Option<bool> {
    provider_instances::derive_provider_instances(&load_settings(state))
        .into_iter()
        .find(|instance| instance.instance_id == *instance_id && instance.driver == *provider)
        .map(|instance| instance.enabled)
}

/// `server.updateProvider`: runs the update command of one account's CLI. A command that fails
/// is reported in the account's `updateState`, not as an error of the request.
pub(crate) async fn update(state: &Arc<AppState>, payload: &Value) -> Result<Value, RpcError> {
    let text = |key: &str| {
        payload[key]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let provider = text("provider").unwrap_or_default();
    let instance_id = text("instanceId");
    let target: Target = (provider.into(), instance_id.unwrap_or(provider).into());
    let refuse = |reason: &str| {
        let of = instance_id.map_or(provider.to_string(), |id| format!("{provider}/{id}"));
        let message = format!("Provider update failed for {of}: {reason}");
        let error = RpcError::with_tag("ServerProviderUpdateError", message)
            .with_extra_field("provider", provider.into())
            .with_extra_field("reason", reason.into());
        match instance_id {
            Some(id) => error.with_extra_field("instanceId", id.into()),
            None => error,
        }
    };
    let unavailable = |enabled: Option<bool>| match (enabled, instance_id) {
        (Some(true), _) => None,
        (None, _) => Some("Provider instance is not configured."),
        (_, Some(_)) => Some("Provider instance is disabled in Saint settings."),
        (_, None) => Some("Provider is disabled in Saint settings."),
    };
    if let Some(reason) = unavailable(enabled(state, &target)) {
        return Err(refuse(reason));
    }
    let settings = load_settings(state);
    let kind: ProviderKind =
        serde_json::from_value(json!(provider)).map_err(|_| refuse("Unknown provider."))?;
    let (found, _) = resolve_configured_binary(state, provider, &target.1)
        .ok_or_else(|| refuse("The provider CLI is not installed on this host."))?;
    let requested = requested_binary(&settings, kind, &target.1);
    let version = known_version(state, &target);
    let update = maintenance::of(kind, &requested, &found, version.as_deref())
        .update
        .ok_or_else(|| refuse("This provider does not support one-click updates."))?;

    if !lock(&state.provider_updates.running).insert(target.clone()) {
        return Err(refuse("An update is already running for this provider."));
    }
    let _running = Running {
        updates: state.provider_updates.clone(),
        target: target.clone(),
    };
    let turn = lock(&state.provider_updates.locks)
        .entry(update.lock)
        .or_default()
        .clone();
    let _turn = match turn.clone().try_lock_owned() {
        Ok(turn) => turn,
        Err(_) => {
            let waiting = "Waiting for another provider update to finish.";
            publish(state, &target, progress("queued", None, None, waiting)).await;
            turn.lock_owned().await
        }
    };
    if let Some(reason) = unavailable(enabled(state, &target)) {
        let message =
            "Provider instance was disabled or removed before its queued update could start.";
        publish(
            state,
            &target,
            progress("failed", None, Some(&now()), message),
        )
        .await;
        return Err(refuse(reason));
    }

    let started = now();
    let running = progress("running", Some(&started), None, "Updating provider.");
    publish(state, &target, running).await;
    if kind == ProviderKind::ClaudeAgent {
        // They keep the old version, and on Windows its files cannot be replaced meanwhile.
        for (thread, _) in state.claude_processes.idle() {
            if !state.turn_runtime.works_in_background(&thread) {
                state.claude_processes.retire_and_wait(&thread).await;
            }
        }
    }
    let (status, message, output) = run(state, &target, &settings, &requested, found, update).await;
    let mut done = progress(status, Some(&started), Some(&now()), &message);
    done["output"] = json!(output);
    Ok(json!({ "providers": publish(state, &target, done).await }))
}

/// Runs the command. Returns how it ended, what to say about it, and what it printed.
async fn run(
    state: &Arc<AppState>,
    target: &Target,
    settings: &Value,
    requested: &str,
    found: PathBuf,
    update: Update,
) -> (&'static str, String, Option<String>) {
    // The CLI itself, or a package manager from the folder the CLI was found in.
    let program = if update.program == requested {
        Some(found)
    } else {
        let beside = update
            .path_first
            .as_ref()
            .and_then(|dir| resolve_binary_path(&dir.join(&update.program).to_string_lossy()));
        beside.or_else(|| resolve_binary_path(&update.program))
    };
    let Some(program) = program else {
        let message = format!("{} was not found on this host.", update.program);
        return ("failed", message, None);
    };
    let mut command = build_spawn_command(&program);
    let environment = crate::provider_accounts::environment(&state.config, settings, &target.1);
    for (name, value) in &environment {
        command.env(name, value);
    }
    if let Some(dir) = &update.path_first {
        let own = environment.iter().find(|(name, _)| name == "PATH");
        let path = own
            .map(|(_, value)| value.into())
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        let dirs = std::iter::once(dir.clone()).chain(std::env::split_paths(&path));
        if let Ok(path) = std::env::join_paths(dirs.collect::<Vec<PathBuf>>()) {
            command.env("PATH", path);
        }
    }
    command.args(&update.args);
    let mut disabled = false;
    let until = async {
        let turned_off = async {
            while enabled(state, target) == Some(true) {
                tokio::time::sleep(ENABLED_POLL).await;
            }
        };
        tokio::select! {
            () = tokio::time::sleep(UPDATE_LIMIT) => {}
            () = turned_off => disabled = true,
        }
    };
    let finished = match bounded_command::run(command, until, MAX_OUTPUT).await {
        Ok(finished) => finished,
        Err(error) => return ("failed", error.to_string(), None),
    };
    let output = printed(&finished);
    if disabled {
        let message = if target.0 == target.1 {
            "Update stopped because the provider was disabled."
        } else {
            "Update stopped because the provider instance was disabled or removed."
        };
        return ("failed", message.into(), output);
    }
    if finished.stopped {
        let message = "Update timed out after 2 minutes. The provider process was stopped.";
        return ("failed", message.into(), output);
    }
    if finished.code != Some(0) {
        let message = match finished.code {
            Some(code) => format!("Update command exited with code {code}."),
            None => "Update command was stopped by a signal.".to_string(),
        };
        return ("failed", message, output);
    }
    state.provider_usage.invalidate_provider(&target.0).await;
    let statuses = match refresh_provider_statuses(state).await {
        Ok(statuses) => statuses,
        Err(error) => return ("failed", error.message, output),
    };
    let statuses = statuses.as_array().into_iter().flatten();
    let advisory = statuses
        .into_iter()
        .find(|status| status["driver"] == target.0 && status["instanceId"] == target.1)
        .map(|status| &status["versionAdvisory"])
        .filter(|advisory| advisory["status"] == "behind_latest");
    match advisory {
        None => ("succeeded", "Provider updated.".into(), output),
        Some(advisory) => {
            let version = |key: &str| advisory[key].as_str().unwrap_or_default();
            let message = format!(
                "Update command completed, but Saint still detects an outdated provider version (installed {}, latest {}).",
                version("currentVersion"),
                version("latestVersion")
            );
            ("unchanged", message, output)
        }
    }
}

fn known_version(state: &AppState, target: &Target) -> Option<String> {
    let cache = state.provider_statuses_cache.read().ok()?;
    let (_, statuses) = cache.as_ref()?;
    let status = statuses
        .as_array()?
        .iter()
        .find(|status| status["driver"] == target.0 && status["instanceId"] == target.1)?;
    status["version"].as_str().map(str::to_string)
}

fn printed(finished: &bounded_command::Finished) -> Option<String> {
    let parts = [&finished.stderr, &finished.stdout];
    let texts: Vec<&str> = parts.iter().map(|text| text.trim()).collect();
    let text = texts.join("\n\n");
    let mut left = MAX_OUTPUT;
    let kept: String = text
        .trim()
        .chars()
        .take_while(|c| {
            let fits = c.len_utf16() <= left;
            left = left.saturating_sub(c.len_utf16());
            fits
        })
        .collect();
    (!kept.is_empty()).then_some(kept)
}

#[cfg(test)]
impl Updates {
    /// Stands in for a lookup, so no test asks the network.
    #[cfg_attr(windows, allow(dead_code))]
    pub(super) fn set_latest(&self, package: &'static str, version: &str) {
        let known = (Instant::now(), Some(version.to_string()));
        lock(&self.latest).insert(Published::Npm(package), known);
    }
}
