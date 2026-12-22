//! Whether each provider account can run a turn: its CLI, version and sign-in (TypeScript
//! `ProviderHealth.ts`). A probe uses the binary, home and variables that a turn of the same
//! account gets, so one account's sign-in never stands in for another's.

mod maintenance;
pub(crate) mod updates;
pub(crate) mod versions;

use std::path::{Path, PathBuf};
use std::time::Duration;

use saint_contracts::ProviderKind;
use saint_providers::generic_cli::{
    allowed_providers_from_env, append_custom_models, default_binary_for_provider,
    default_models_for_provider, display_name_for_provider, expand_tilde,
    parse_antigravity_model_lines, strip_ansi, ProviderModelInfo,
};
use serde_json::{json, Value};

use crate::bounded_command::{self, Finished};
use crate::provider_instances::{self, ProviderInstance};
use crate::provider_runtime::{
    apply_claude_process_env, build_spawn_command, claude_credentials_are_usable,
};
use crate::rpc::orchestration::resolve_configured_binary;
use crate::rpc::server_and_provider::codex_home;
use crate::AppState;

const PROBE_LIMIT: Duration = Duration::from_secs(10);
const MAX_PROBE_BYTES: usize = 1024 * 1024;
/// The first Codex release that honors `CODEX_SQLITE_HOME`.
const MINIMUM_CODEX: &str = "0.105.0";
const MINIMUM_CODEX_AUTO: &str = "0.124.0";
const MINIMUM_CLAUDE_AUTO: &str = "2.1.111";
/// The first Antigravity release with `--new-project`.
const MINIMUM_ANTIGRAVITY: &str = "1.0.12";
const MINIMUM_ANTIGRAVITY_AUTO: &str = "1.5.4";
const TIMED_OUT: &str = "Timed out while running command.";

/// One account, set up as a turn would run it.
struct Account<'a> {
    state: &'a AppState,
    settings: &'a Value,
    instance: &'a ProviderInstance,
    kind: ProviderKind,
    /// The CLI's own name in messages.
    name: String,
    /// The binary as the settings name it.
    requested: String,
    binary: Option<PathBuf>,
    environment: Vec<(String, String)>,
}

/// What the probes of one account found.
#[derive(Default)]
struct Health {
    /// Why the account cannot run at all.
    broken: Option<String>,
    /// A probe ran out of time, so this says little about the account.
    timed_out: bool,
    version: Option<String>,
    signed_in: Option<bool>,
    auth: Option<(&'static str, &'static str)>,
    supports_auto: Option<bool>,
    voice: Option<bool>,
    message: Option<String>,
    models: Vec<ProviderModelInfo>,
}

impl Health {
    fn broken(message: impl Into<String>) -> Self {
        Self {
            broken: Some(message.into()),
            ..Self::default()
        }
    }
}

/// The binary the settings choose for an account, as `resolve_configured_binary` reads them.
fn requested_binary(settings: &Value, kind: ProviderKind, instance_id: &str) -> String {
    let configured = |value: &Value| {
        let value = value.as_str().map(str::trim)?;
        (!value.is_empty()).then(|| value.to_string())
    };
    configured(&settings["providerInstances"][instance_id]["config"]["binaryPath"])
        .or_else(|| configured(&settings["providers"][kind.as_str()]["binaryPath"]))
        .unwrap_or_else(|| default_binary_for_provider(kind).to_string())
}

impl<'a> Account<'a> {
    fn of(
        state: &'a AppState,
        settings: &'a Value,
        instance: &'a ProviderInstance,
    ) -> Option<Self> {
        let kind: ProviderKind = serde_json::from_value(json!(instance.driver)).ok()?;
        let raw = &settings["providerInstances"][&instance.instance_id];
        let named = raw["displayName"].as_str().map(str::trim);
        let name = match named.filter(|name| !name.is_empty()) {
            Some(name) => name.to_string(),
            None if instance.is_default => display_name_for_provider(kind).to_string(),
            None if raw.is_object() => instance.instance_id.clone(),
            // An older Codex account, which has a label instead.
            None => instance.display_name.clone(),
        };
        Some(Self {
            state,
            settings,
            instance,
            kind,
            name,
            requested: requested_binary(settings, kind, &instance.instance_id),
            binary: resolve_configured_binary(state, kind.as_str(), &instance.instance_id)
                .map(|(path, _)| path),
            environment: provider_instances::environment(settings, &instance.instance_id),
        })
    }

    fn command(&self, binary: &Path) -> tokio::process::Command {
        let mut command = build_spawn_command(binary);
        for (name, value) in &self.environment {
            command.env(name, value);
        }
        command
    }

    /// A variable as the CLI will see it.
    fn variable(&self, name: &str) -> Option<String> {
        let own = self.environment.iter().find(|(key, _)| key == name);
        let value = match own {
            Some((_, value)) => value.clone(),
            None => std::env::var(name).ok()?,
        };
        (!value.trim().is_empty()).then_some(value)
    }

    /// The version a CLI prints. A CLI that cannot do that will not run a turn either.
    async fn version(
        &self,
        command: tokio::process::Command,
    ) -> Result<Option<String>, Box<Health>> {
        let failed = |detail: String| {
            let name = &self.name;
            Health::broken(format!(
                "{name} CLI is installed but failed to run. {detail}"
            ))
        };
        match probe(command, &["--version"]).await {
            Err(error) => Err(failed(error.to_string()).into()),
            Ok(finished) if finished.stopped => Err(Health {
                timed_out: true,
                ..failed(TIMED_OUT.into())
            }
            .into()),
            Ok(finished) if finished.code != Some(0) => Err(failed(detail(&finished)).into()),
            Ok(finished) => Ok(versions::find(&printed(&finished))),
        }
    }

    async fn check(&self) -> Health {
        if self.kind == ProviderKind::Opencode {
            if let Some((url, _)) = self.external_server() {
                return match reqwest::Url::parse(&url) {
                    Err(_) => Health::broken("Configured OpenCode server URL is invalid."),
                    // Saint starts no CLI for it, so there is nothing to probe.
                    Ok(mut url) => {
                        let _ = url.set_username("").and_then(|()| url.set_password(None));
                        let message = format!("OpenCode will use the configured server at {url}.");
                        Health {
                            message: Some(message),
                            ..Health::default()
                        }
                    }
                };
            }
        }
        let Some(binary) = &self.binary else {
            return Health::broken(format!(
                "{} CLI ({}) is not installed or not executable.",
                self.name, self.requested
            ));
        };
        match self.kind {
            ProviderKind::Codex => self.check_codex(binary).await,
            ProviderKind::ClaudeAgent => self.check_claude(binary).await,
            ProviderKind::Antigravity => self.check_antigravity(binary).await,
            ProviderKind::Opencode => match self.version(self.command(binary)).await {
                Err(health) => *health,
                Ok(version) => Health {
                    version,
                    ..Health::default()
                },
            },
        }
    }

    fn external_server(&self) -> Option<(String, Option<String>)> {
        crate::rpc::orchestration::opencode::Account::external(
            self.settings,
            &self.instance.instance_id,
        )
    }

    async fn check_codex(&self, binary: &Path) -> Health {
        let home = match codex_home(self.settings, &self.instance.instance_id) {
            Ok(home) => home,
            Err(message) => return Health::broken(message),
        };
        let command = || {
            let mut command = self.command(binary);
            if let Some(home) = &home {
                command.env("CODEX_HOME", home);
            }
            command
        };
        let version = match self.version(command()).await {
            Ok(Some(version)) => version,
            Ok(None) => return Health::broken(format!("Codex CLI version check succeeded but returned an unrecognized version. Saint requires a verifiable v{MINIMUM_CODEX} or newer installation; upgrade or reinstall Codex and restart Saint.")),
            Err(health) => return *health,
        };
        if !versions::at_least(Some(&version), MINIMUM_CODEX) {
            return Health::broken(format!("Codex CLI v{version} is too old for Saint. Upgrade to v{MINIMUM_CODEX} or newer and restart Saint."));
        }
        let mut health = Health {
            supports_auto: Some(versions::at_least(Some(&version), MINIMUM_CODEX_AUTO)),
            version: Some(version),
            ..Health::default()
        };
        let home = home
            .clone()
            .or_else(|| self.variable("CODEX_HOME").map(PathBuf::from))
            .unwrap_or_else(|| self.state.config.home_dir.join(".codex"));
        if uses_another_model_provider(&home) {
            // It signs in with variables of its own, which `codex login` knows nothing about.
            health.message =
                Some("Using a custom Codex model provider; OpenAI login check skipped.".into());
            return health;
        }
        let login = ["-c", "mcp_servers={}", "login", "status"];
        let Ok(finished) = probe(command(), &login).await else {
            return health;
        };
        health.timed_out = finished.stopped;
        let said = printed(&finished).to_lowercase();
        let signed_out = [
            "not logged in",
            "login required",
            "authentication required",
            "run `codex login`",
            "run codex login",
        ];
        if signed_out.iter().any(|text| said.contains(text)) {
            health.signed_in = Some(false);
        } else if finished.code == Some(0) {
            health.signed_in = Some(true);
            let line = |start: &str| said.lines().any(|line| line.trim().starts_with(start));
            // Dictation goes through ChatGPT, so an API key cannot use it.
            if line("logged in using chatgpt") {
                health.auth = Some(("oauth", "ChatGPT OAuth"));
                health.voice = Some(true);
            } else if line("logged in using an api key") {
                health.auth = Some(("api-key", "OpenAI API key"));
                health.voice = Some(false);
            }
        }
        health
    }

    async fn check_claude(&self, binary: &Path) -> Health {
        let config = &self.settings["providerInstances"][&self.instance.instance_id]["config"];
        let shared = &self.settings["providers"]["claudeAgent"];
        // As a turn chooses it.
        let config_dir = [
            &config["homePath"],
            &config["configDir"],
            &shared["homePath"],
        ]
        .into_iter()
        .filter_map(|value| value.as_str().map(str::trim))
        .find(|value| !value.is_empty())
        .map(expand_tilde);
        let command = || {
            let mut command = self.command(binary);
            command.env_remove("CLAUDECODE");
            if let Some(dir) = &config_dir {
                command.env("CLAUDE_CONFIG_DIR", dir);
            }
            apply_claude_process_env(
                &mut command,
                &self.state.config.home_dir,
                config_dir.as_deref(),
                &self.environment,
                false,
            );
            command
        };
        let version = match self.version(command()).await {
            Ok(version) => version,
            Err(health) => return *health,
        };
        let mut health = Health {
            supports_auto: Some(versions::at_least(version.as_deref(), MINIMUM_CLAUDE_AUTO)),
            version,
            ..Health::default()
        };
        let mut sign_in = |auth: Option<(&'static str, &'static str)>| {
            health.signed_in = Some(true);
            health.auth = auth;
        };
        let home = config_dir
            .clone()
            .or_else(|| self.variable("CLAUDE_CONFIG_DIR").map(PathBuf::from))
            .unwrap_or_else(|| self.state.config.home_dir.join(".claude"));
        let other_service = ["BEDROCK", "VERTEX", "FOUNDRY"]
            .iter()
            .any(|name| self.variable(&format!("CLAUDE_CODE_USE_{name}")).is_some());
        if other_service {
            sign_in(None);
        } else if claude_credentials_are_usable(&home.join(".credentials.json")) {
            sign_in(Some(("oauth", "Claude subscription")));
        } else if self.variable("ANTHROPIC_API_KEY").is_some() {
            sign_in(Some(("api-key", "Anthropic API key")));
        } else if self.variable("CLAUDE_CODE_OAUTH_TOKEN").is_some() {
            sign_in(Some(("oauth", "Claude OAuth token")));
        } else {
            // `claude auth status` is avoided on purpose: it can redeem a single-use refresh
            // token that a running session still needs. This sends no prompt.
            let mut command = command();
            command.args(saint_providers::claude_discovery::PROBE_ARGS);
            let started = std::time::Instant::now();
            let answer =
                saint_providers::claude_discovery::run_initialize_probe(command, PROBE_LIMIT).await;
            health.timed_out = answer.is_err() && started.elapsed() >= PROBE_LIMIT;
            let account = answer.ok().map(|answer| answer["account"].clone());
            health.signed_in = account.filter(Value::is_object).map(|a| signed_in(&a));
            if cfg!(target_os = "macos") && health.signed_in == Some(true) {
                health.auth = Some(("oauth", "macOS Keychain"));
            }
        }
        health
    }

    async fn check_antigravity(&self, binary: &Path) -> Health {
        let command = || {
            let mut command = self.command(binary);
            command
                .env("NO_BROWSER", "true")
                // Its updater can flash a console window on Windows.
                .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
            command
        };
        // `agy models` takes seconds, so both run together.
        let (version, models) =
            tokio::join!(self.version(command()), probe(command(), &["models"]));
        let version = match version {
            Ok(version) => version,
            Err(health) => return *health,
        };
        if version.is_some() && !versions::at_least(version.as_deref(), MINIMUM_ANTIGRAVITY) {
            let old = version.unwrap_or_default();
            return Health::broken(format!("Antigravity CLI {old} is too old for Saint. Upgrade to {MINIMUM_ANTIGRAVITY} or newer."));
        }
        let mut health = Health {
            supports_auto: Some(versions::at_least(
                version.as_deref(),
                MINIMUM_ANTIGRAVITY_AUTO,
            )),
            version,
            ..Health::default()
        };
        let Ok(finished) = models else {
            return health;
        };
        health.timed_out = finished.stopped;
        let said = printed(&finished).to_lowercase();
        let signed_out = [
            "not logged into antigravity",
            "not logged in",
            "please run `agy login`",
            "authentication required",
        ];
        if signed_out.iter().any(|text| said.contains(text)) {
            health.signed_in = Some(false);
        } else if finished.code == Some(0) && !finished.stdout.trim().is_empty() {
            health.signed_in = Some(true);
            health.models = parse_antigravity_model_lines(&finished.stdout);
        }
        health
    }

    fn status(&self, health: Health, checked_at: &str) -> Value {
        let kind = self.kind.as_str();
        let enabled = self.instance.enabled;
        let available = enabled && health.broken.is_none();
        let signed_out = health.signed_in == Some(false);
        let status = if !enabled {
            "warning"
        } else if !available || signed_out {
            "error"
        } else if self.kind == ProviderKind::Antigravity && health.signed_in.is_none() {
            "warning"
        } else {
            "ready"
        };
        let sign_in = || {
            let (name, binary) = (&self.name, &self.requested);
            format!("{name} CLI is not signed in. Sign in via `{binary}`.")
        };
        let message = health
            .broken
            .or_else(|| signed_out.then(sign_in))
            .or(health.message)
            .filter(|_| enabled);
        let mut models = health.models;
        if models.is_empty() {
            models = default_models_for_provider(self.kind);
        }
        append_custom_models(&mut models, Some(&self.settings["providers"][kind]));
        append_custom_models(
            &mut models,
            Some(&self.settings["providerInstances"][&self.instance.instance_id]["config"]),
        );
        let mut status = json!({
            "provider": kind,
            "driver": kind,
            "instanceId": self.instance.instance_id,
            "displayName": self.name,
            "name": self.name,
            "binary": self.requested,
            "enabled": enabled,
            "installed": self.binary.is_some(),
            "available": available,
            "availability": if available { "available" } else { "unavailable" },
            "status": status,
            "authStatus": match health.signed_in {
                Some(true) => "authenticated",
                Some(false) => "unauthenticated",
                None => "unknown",
            },
            "checkedAt": checked_at,
            "models": models,
        });
        let reason = if !enabled {
            Some(format!("{} is disabled in Settings.", self.name))
        } else if !available || signed_out {
            message.clone()
        } else {
            None
        };
        let mut set = |key: &str, value: Option<Value>| {
            if let Some(value) = value {
                status[key] = value;
            }
        };
        set("unavailableReason", reason.map(Value::from));
        set("message", message.map(Value::from));
        set("authType", health.auth.map(|(kind, _)| json!(kind)));
        set("authLabel", health.auth.map(|(_, label)| json!(label)));
        set("version", health.version.map(Value::from));
        set("voiceTranscriptionAvailable", health.voice.map(Value::from));
        if let Some(supported) = health.supports_auto {
            set("supportsAutoRuntimeMode", Some(json!(supported)));
            // The web trusts the answer above only for the binary it was asked of.
            set("autoRuntimeModeBinaryPath", Some(json!(self.requested)));
        }
        status
    }
}

async fn probe(mut command: tokio::process::Command, args: &[&str]) -> std::io::Result<Finished> {
    command.args(args);
    bounded_command::run(command, tokio::time::sleep(PROBE_LIMIT), MAX_PROBE_BYTES).await
}

fn printed(finished: &Finished) -> String {
    strip_ansi(&format!("{}\n{}", finished.stdout, finished.stderr))
}

/// The CLI's own words about a failure, else its exit code.
fn detail(finished: &Finished) -> String {
    let texts = [&finished.stderr, &finished.stdout];
    let said = texts
        .iter()
        .map(|text| strip_ansi(text).trim().to_string())
        .find(|text| !text.is_empty());
    match (said, finished.code) {
        (Some(said), _) => crate::cyber_security::findings::clip(&said, 400),
        (None, Some(code)) => format!("Command exited with code {code}."),
        (None, None) => "Command was stopped by a signal.".into(),
    }
}

/// Whether `config.toml` sends Codex to a service other than OpenAI.
fn uses_another_model_provider(home: &Path) -> bool {
    let Some(config) = std::fs::read_to_string(home.join("config.toml"))
        .ok()
        .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
    else {
        return false;
    };
    let text = |item: Option<&toml_edit::Item>| {
        item.and_then(toml_edit::Item::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let profile = text(config.get("profile"))
        .and_then(|name| text(config.get("profiles")?.get(&name)?.get("model_provider")));
    profile
        .or_else(|| text(config.get("model_provider")))
        .is_some_and(|provider| provider != "openai")
}

/// TypeScript `claudeAuthStatusFromSessionAccount`.
fn signed_in(account: &Value) -> bool {
    let named = |key: &str| {
        let value = account[key].as_str().map(str::trim)?;
        (!value.is_empty()).then_some(value)
    };
    named("apiProvider").is_some_and(|provider| provider != "firstParty")
        || account["tokenSource"].as_str() != Some("none")
        || named("apiKeySource").is_some_and(|source| source != "none")
        || named("email").is_some()
        || named("subscriptionType").is_some()
}

/// Built-in accounts in their usual order, then the others by id.
fn instances(settings: &Value) -> Vec<ProviderInstance> {
    let allowed = allowed_providers_from_env();
    let (mut found, mut others): (Vec<_>, Vec<_>) =
        provider_instances::derive_provider_instances(settings)
            .into_iter()
            .filter(|instance| {
                let allowed = allowed.as_ref();
                allowed.map_or(true, |allowed| allowed.contains(&instance.driver))
            })
            .partition(|instance| instance.is_default);
    others.sort_by(|a, b| a.instance_id.cmp(&b.instance_id));
    found.append(&mut others);
    found
}

/// Probes every account. `previous` are the last known statuses: a probe that ran out of time
/// does not make an account that worked look broken.
pub(crate) fn check_all(state: &AppState, settings: &Value, previous: Option<&Value>) -> Value {
    // JavaScript `toISOString()` form, as TypeScript `checkedAt`.
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let instances = instances(settings);
    let accounts: Vec<Account> = instances
        .iter()
        .filter_map(|instance| Account::of(state, settings, instance))
        .collect();
    let checks = accounts.iter().map(|account| async {
        // A disabled account starts no program.
        let health = if account.instance.enabled {
            account.check().await
        } else {
            Health::default()
        };
        let timed_out = health.timed_out;
        let mut status = account.status(health, &now);
        if timed_out {
            if let Some(known) = known_good(previous, &status) {
                status = known;
                status["checkedAt"] = json!(now);
            }
        }
        status
    });
    // Callers may be on a runtime worker, which must not start another runtime itself.
    let statuses: Vec<Value> = std::thread::scope(|scope| {
        let probes = scope.spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            runtime.map(|runtime| runtime.block_on(futures_util::future::join_all(checks)))
        });
        match probes.join() {
            Ok(Ok(statuses)) => statuses,
            Ok(Err(error)) => {
                tracing::warn!(%error, "provider probes could not start");
                Vec::new()
            }
            Err(panic) => std::panic::resume_unwind(panic),
        }
    });
    Value::Array(statuses)
}

fn known_good(previous: Option<&Value>, status: &Value) -> Option<Value> {
    let same = |known: &&Value| {
        ["driver", "instanceId", "binary", "displayName"]
            .iter()
            .all(|key| known[*key] == status[*key])
    };
    let known = previous?.as_array()?.iter().find(same)?;
    (known["available"] == true && known["status"] == "ready").then(|| known.clone())
}

#[cfg(test)]
mod tests;
