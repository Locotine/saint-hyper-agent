//! Queued Hub work waits while the account it would run on is nearly out of quota.
//!
//! The Hub's `limits.pauseAtUsagePercent` turns this on. Running work is left alone; a queued
//! task starts by itself once the provider's window is below the limit again or has reset. An
//! account whose usage nobody can read never holds work back.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use serde_json::Value;

use crate::AppState;
use saint_sqlite::repo_project_agent::ProjectAgentConfigRow;

/// `list_provider_usage` caches for longer than this (Claude for 15 minutes), so a refresh is
/// usually free.
const REFRESH_AFTER: Duration = Duration::from_secs(60);
const READ_TIMEOUT: Duration = Duration::from_secs(45);
/// How long an account's last limits count after its usage stopped being readable.
const KEEP_FOR: Duration = Duration::from_secs(30 * 60);
const CHECKING: &str = "Checking the remaining quota";

#[derive(Default)]
struct Reading {
    asked_at: Option<Instant>,
    answered: bool,
    /// The limits of each account, by the id its usage snapshot carries.
    accounts: HashMap<String, (Instant, Vec<Value>)>,
}

impl Reading {
    fn record(&mut self, snapshots: Vec<Value>) {
        let now = Instant::now();
        self.answered = true;
        self.accounts
            .retain(|_, (at, _)| now.duration_since(*at) < KEEP_FOR);
        for snapshot in snapshots {
            let limits = snapshot["limits"].as_array().cloned().unwrap_or_default();
            if let (Some(id), false) = (snapshot["instanceId"].as_str(), limits.is_empty()) {
                self.accounts.insert(id.to_string(), (now, limits));
            }
        }
    }

    /// Codex accounts report under their own id, but a selection names their instance.
    fn limits(&self, instance: &str) -> &[Value] {
        self.accounts
            .iter()
            .find(|(id, _)| {
                id.as_str() == instance
                    || crate::provider_instances::codex_account_instance_id(id) == instance
            })
            .map_or(&[], |(_, (_, limits))| limits)
    }
}

/// The last usage reading of each provider.
#[derive(Default)]
pub(crate) struct HubQuota(Mutex<HashMap<String, Reading>>);

impl HubQuota {
    fn with<T>(&self, provider: &str, f: impl FnOnce(&mut Reading) -> T) -> T {
        let mut readings = self.0.lock().unwrap_or_else(|e| e.into_inner());
        f(readings.entry(provider.to_string()).or_default())
    }

    #[cfg(test)]
    pub(super) fn set(&self, provider: &str, snapshots: Vec<Value>) {
        self.with(provider, |reading| {
            reading.asked_at = Some(Instant::now());
            reading.record(snapshots);
        });
    }
}

/// Reads the provider's usage in the background: the queue must not wait for the network.
fn refresh(state: &Arc<AppState>, provider: &str) {
    let due = state.hub_quota.with(provider, |reading| {
        let due = reading
            .asked_at
            .map_or(true, |at| at.elapsed() >= REFRESH_AFTER);
        if due {
            reading.asked_at = Some(Instant::now());
        }
        due
    });
    if !due {
        return;
    }
    let (state, provider) = (state.clone(), provider.to_string());
    tokio::spawn(async move {
        let read = crate::provider_usage::list_provider_usage(
            state.clone(),
            false,
            Some(provider.clone()),
        );
        let snapshots = tokio::time::timeout(READ_TIMEOUT, read)
            .await
            .unwrap_or_default();
        state
            .hub_quota
            .with(&provider, |reading| reading.record(snapshots));
    });
}

/// Why each queued task that has to wait for quota does, by task id. A Hub that starts nothing
/// anyway needs no reading.
pub(super) fn held(
    state: &Arc<AppState>,
    hub: &ProjectAgentConfigRow,
    records: &[Value],
) -> HashMap<String, String> {
    let active = hub.enabled && hub.paused_at.is_none() && hub.archived_at.is_none();
    let pause_at = hub.limits["pauseAtUsagePercent"].as_i64();
    let Some(pause_at) = pause_at.filter(|_| active) else {
        return HashMap::new();
    };
    let mut held = HashMap::new();
    for record in records.iter().filter(|r| r["state"] == "queued") {
        let target = &record["creationSpec"]["target"];
        let (Some(id), Some(provider)) = (record["id"].as_str(), target["provider"].as_str())
        else {
            continue;
        };
        refresh(state, provider);
        let model = target["model"].as_str().unwrap_or_default();
        let instance = target["instanceId"].as_str().unwrap_or(provider);
        let reason = state.hub_quota.with(provider, |reading| {
            if !reading.answered {
                return Some(CHECKING.to_string());
            }
            full_window(reading.limits(instance), provider, model, pause_at as f64)
                .map(|window| reason(provider, window))
        });
        if let Some(reason) = reason {
            held.insert(id.to_string(), reason);
        }
    }
    held
}

fn resets_at(limit: &Value) -> Option<DateTime<Utc>> {
    let raw = limit["resetsAt"].as_str()?;
    Some(DateTime::parse_from_rfc3339(raw).ok()?.with_timezone(&Utc))
}

/// Whether a limit counts for a model: the account's own windows always do, a window named
/// after a model or a group of models only for those.
fn applies(limit: &Value, provider: &str, model: &str) -> bool {
    let model = model.to_lowercase();
    // These are OpenCode Go's limits; OpenCode's other providers have their own.
    if provider == "opencode" && !model.starts_with("opencode-go/") {
        return false;
    }
    match limit["window"].as_str().unwrap_or_default() {
        "5h" | "Weekly" | "Monthly" => true,
        name => !name.is_empty() && model.contains(&name.to_lowercase()),
    }
}

/// The window that keeps the model waiting: of those at the limit, the one that opens last.
fn full_window<'a>(
    limits: &'a [Value],
    provider: &str,
    model: &str,
    pause_at: f64,
) -> Option<&'a Value> {
    limits
        .iter()
        .filter(|limit| applies(limit, provider, model))
        .filter(|limit| limit["usedPercent"].as_f64().is_some_and(|p| p >= pause_at))
        .filter(|limit| resets_at(limit).map_or(true, |at| at > Utc::now()))
        .max_by_key(|limit| resets_at(limit).unwrap_or(DateTime::<Utc>::MAX_UTC))
}

fn reason(provider: &str, limit: &Value) -> String {
    let name = match provider {
        "claudeAgent" => "Claude",
        "codex" => "Codex",
        "antigravity" => "Antigravity",
        "opencode" => "OpenCode Go",
        other => other,
    };
    let window = limit["window"].as_str().unwrap_or_default();
    let used = limit["usedPercent"].as_f64().unwrap_or_default();
    let mut text = format!("Waiting for quota: {name} {window} limit is {used:.0}% used");
    if let Some(at) = resets_at(limit) {
        let at = at.with_timezone(&Local);
        let format = if at.date_naive() == Local::now().date_naive() {
            "%H:%M"
        } else {
            "%b %-d, %H:%M"
        };
        text.push_str(&format!(", resets {}", at.format(format)));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(minutes: i64) -> String {
        (Utc::now() + chrono::Duration::minutes(minutes)).to_rfc3339()
    }

    #[test]
    fn a_model_waits_for_the_account_and_its_own_windows_only() {
        let limits = [
            json!({ "window": "5h", "usedPercent": 40.0, "resetsAt": at(60) }),
            json!({ "window": "Weekly", "usedPercent": 70.0, "resetsAt": at(900) }),
            json!({ "window": "Opus", "usedPercent": 93.0, "resetsAt": at(900) }),
        ];
        let window = |model: &str, pause_at: f64| {
            full_window(&limits, "claudeAgent", model, pause_at).map(|l| l["window"].clone())
        };
        assert_eq!(window("claude-opus-5-6", 90.0), Some(json!("Opus")));
        assert_eq!(window("claude-sonnet-5-6", 90.0), None);
        assert_eq!(window("claude-sonnet-5-6", 70.0), Some(json!("Weekly")));
    }

    #[test]
    fn a_window_that_has_reset_is_open_and_the_last_one_to_open_is_named() {
        let limits = [
            json!({ "window": "5h", "usedPercent": 99.0, "resetsAt": at(-1) }),
            json!({ "window": "Weekly", "usedPercent": 50.0 }),
        ];
        assert!(full_window(&limits, "codex", "gpt-5.4", 80.0).is_none());
        let both = [
            json!({ "window": "Weekly", "usedPercent": 91.0, "resetsAt": at(5000) }),
            json!({ "window": "5h", "usedPercent": 99.0, "resetsAt": at(30) }),
        ];
        let window = full_window(&both, "codex", "gpt-5.4", 80.0).unwrap();
        assert!(reason("codex", window)
            .starts_with("Waiting for quota: Codex Weekly limit is 91% used, resets "));
    }

    #[test]
    fn opencode_go_limits_only_hold_opencode_go_models() {
        let limits = [json!({ "window": "5h", "usedPercent": 99.0 })];
        assert!(full_window(&limits, "opencode", "openai/gpt-5.4", 80.0).is_none());
        assert!(full_window(&limits, "opencode", "opencode-go/glm-5", 80.0).is_some());
    }

    #[test]
    fn a_failed_reading_keeps_the_last_limits_of_the_account() {
        let quota = HubQuota::default();
        let full = json!([{ "window": "5h", "usedPercent": 99.0 }]);
        quota.set("codex", vec![json!({ "instanceId": "work", "limits": full })]);
        quota.set("codex", vec![json!({ "instanceId": "work", "limits": [] })]);
        let instance = crate::provider_instances::codex_account_instance_id("work");
        quota.with("codex", |reading| {
            assert_eq!(reading.limits(&instance).len(), 1);
            assert!(reading.limits("codex").is_empty());
        });
    }
}
