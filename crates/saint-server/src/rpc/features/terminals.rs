//! `terminal.*`: the shells shown in the app, and the terminals a provider account is signed
//! in with (TypeScript `terminal/` and `providerAuthentication.ts`).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use saint_terminal::managed::{inherited, private_dir, AccountCommand, Commands};
use saint_terminal::{identity, SignIn, TerminalError, TerminalOpenOptions};
use serde_json::{json, Value};

use super::req_str;
use crate::provider_accounts;
use crate::provider_instances::{self, ProviderInstance};
use crate::rpc::orchestration::resolve_configured_binary;
use crate::rpc::server_and_provider::load_settings;
use crate::rpc_ws::RpcError;
use crate::AppState;

const DEFAULT_TERMINAL: &str = "default";
const COMMANDS: [(&str, &str); 4] = [
    ("codex", "codex"),
    ("claudeAgent", "claude"),
    ("antigravity", "agy"),
    ("opencode", "opencode"),
];

fn failed(error: TerminalError) -> RpcError {
    let message = error.to_string();
    match error {
        TerminalError::Busy => RpcError::with_code(message, "TERMINAL_BUSY"),
        _ => RpcError::new(message),
    }
}

/// Starting, stopping and typing wait on programs, so they run off the async runtime.
async fn blocking<T: Send + 'static>(
    state: &Arc<AppState>,
    work: impl FnOnce(&AppState) -> Result<T, RpcError> + Send + 'static,
) -> Result<T, RpcError> {
    let state = state.clone();
    tokio::task::spawn_blocking(move || work(&state))
        .await
        .map_err(|error| RpcError::new(format!("The terminal stopped unexpectedly: {error}")))?
}

pub(super) async fn handle(
    state: &Arc<AppState>,
    method: &str,
    payload: &Value,
    scope: Option<&str>,
) -> Result<Value, RpcError> {
    let thread_id = req_str(payload, "threadId")?.to_string();
    let named = payload["terminalId"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let terminal_id = named.clone().unwrap_or_else(|| DEFAULT_TERMINAL.into());
    let size = |key: &str| {
        let size = payload[key].as_u64()?;
        Some(u16::try_from(size).unwrap_or(u16::MAX))
    };
    let (cols, rows) = (size("cols"), size("rows"));
    let only_if_idle = payload["onlyIfIdle"] == true;
    match method {
        "terminal.open" => {
            let account = payload["providerAuthInstanceId"].as_str();
            let (sign_in, cwd, env) = match account.map(str::trim).filter(|id| !id.is_empty()) {
                Some(account) => {
                    let (sign_in, cwd) = sign_in(state, account).await?;
                    (Some(sign_in), cwd, None)
                }
                None => {
                    let env = environment(state, payload, scope).await;
                    (None, req_str(payload, "cwd")?.to_string(), Some(env))
                }
            };
            let options = TerminalOpenOptions {
                thread_id,
                terminal_id,
                cwd,
                shell: payload["shell"].as_str().map(str::to_string),
                cols: cols.unwrap_or(120),
                rows: rows.unwrap_or(30),
                env,
                initial_command: payload["initialCommand"].as_str().map(str::to_string),
                stream_output: payload["streamOutput"].as_bool(),
                sign_in,
            };
            blocking(state, move |state| {
                if options.sign_in.is_none() {
                    state.terminal.set_commands(commands(state));
                }
                state.terminal.open(options).map_err(failed)
            })
            .await
            .map(|snapshot| json!(snapshot))
        }
        "terminal.write" => {
            let data = req_data(payload)?.to_string();
            let thread = thread_id.clone();
            let command = blocking(state, move |state| {
                let terminal = &state.terminal;
                terminal
                    .write_with_options(&thread, &terminal_id, &data, only_if_idle)
                    .map_err(failed)
            })
            .await?;
            if let Some(command) = command {
                rename_thread(state, &thread_id, &command.title).await;
            }
            Ok(Value::Null)
        }
        "terminal.resize" => state
            .terminal
            .resize(
                &thread_id,
                &terminal_id,
                cols.unwrap_or(120),
                rows.unwrap_or(30),
            )
            .map(|()| Value::Null)
            .map_err(failed),
        "terminal.clear" => state
            .terminal
            .clear(&thread_id, &terminal_id)
            .map(|()| Value::Null)
            .map_err(failed),
        "terminal.restart" => {
            let env = environment(state, payload, scope).await;
            let cwd = payload["cwd"].as_str().map(str::to_string);
            blocking(state, move |state| {
                state.terminal.set_commands(commands(state));
                let terminal = &state.terminal;
                terminal
                    .restart(&thread_id, &terminal_id, cwd, cols, rows, Some(env))
                    .map_err(failed)
            })
            .await
            .map(|snapshot| json!(snapshot))
        }
        "terminal.close" => {
            let delete_history = payload["deleteHistory"] == true;
            blocking(state, move |state| {
                let (terminal, id) = (&state.terminal, named.as_deref());
                terminal
                    .close_with_options(&thread_id, id, only_if_idle, delete_history)
                    .map_err(failed)
            })
            .await
            .map(|()| Value::Null)
        }
        "terminal.ackOutput" => {
            let bytes = payload["bytes"].as_u64().filter(|bytes| *bytes >= 1);
            let bytes = bytes.and_then(|bytes| usize::try_from(bytes).ok());
            let bytes = bytes.ok_or_else(|| {
                RpcError::with_code("bytes must be a positive integer", "INVALID_INPUT")
            })?;
            state
                .terminal
                .ack_output(&thread_id, &terminal_id, bytes)
                .map(|()| Value::Null)
                .map_err(failed)
        }
        _ => Err(RpcError::with_code(
            format!("Unknown method {method}"),
            "METHOD_NOT_FOUND",
        )),
    }
}

fn req_data(payload: &Value) -> Result<&str, RpcError> {
    let data = payload["data"].as_str().filter(|data| !data.is_empty());
    data.ok_or_else(|| RpcError::with_code("data is required", "INVALID_INPUT"))
}

/// The variables of a shell besides the server's own: a GitLab sign-in and what was asked for.
async fn environment(
    state: &AppState,
    payload: &Value,
    scope: Option<&str>,
) -> HashMap<String, String> {
    let mut env = state.gitlab_auth.child_env_for_scope(scope).await;
    for (name, value) in payload["env"].as_object().into_iter().flatten() {
        if let Some(value) = value.as_str() {
            env.insert(name.clone(), value.to_string());
        }
    }
    env
}

/// Names a thread opened as a terminal after the first command run in it. Only a title, so it
/// never fails what was typed.
async fn rename_thread(state: &Arc<AppState>, thread_id: &str, title: &str) {
    let shell = crate::thread_git_metadata::thread_shell(state, thread_id);
    let current = shell.as_ref().and_then(|thread| thread["title"].as_str());
    if current.map(str::trim) != Some(identity::GENERIC_TITLE) {
        return;
    }
    let command = json!({
        "type": "thread.meta.update",
        "commandId": format!("server:terminal-title-rename:{}", uuid::Uuid::new_v4()),
        "threadId": thread_id,
        "title": title,
    });
    if let Err(error) = crate::rpc::orchestration::dispatch_command(state.clone(), command).await {
        tracing::debug!(thread_id, error = %error.message, "terminal thread was not renamed");
    }
}

fn command_of(driver: &str) -> &'static str {
    let found = COMMANDS.iter().find(|(kind, _)| *kind == driver);
    found.map_or("", |(_, command)| command)
}

/// The command that runs an account in a terminal, such as `codex-work` (TypeScript
/// `providerCliCommandName`, which Settings shows).
fn account_command_name(instance: &ProviderInstance, config: &Value) -> String {
    let alias = config["cliAlias"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default();
    let is_name = alias.len() <= 64
        && alias.starts_with(|c: char| c.is_ascii_alphabetic())
        && alias
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && COMMANDS.iter().all(|(_, command)| *command != alias);
    if is_name {
        return alias.to_string();
    }
    let command = command_of(&instance.driver);
    let id = instance.instance_id.as_str();
    if instance.is_default {
        return format!("{command}-default");
    }
    let mut prefixes = [instance.driver.to_lowercase(), command.to_string()];
    prefixes.sort_by_key(|prefix| std::cmp::Reverse(prefix.len()));
    let lower = id.to_lowercase();
    let rest = prefixes.iter().find_map(|prefix| {
        let after = lower.strip_prefix(prefix.as_str())?;
        after
            .starts_with(['_', '-'])
            .then(|| id.get(prefix.len() + 1..))?
    });
    let mut slug = String::new();
    let mut before = ' ';
    for c in rest.unwrap_or(id).chars() {
        let word_starts =
            c.is_ascii_uppercase() && (before.is_ascii_lowercase() || before.is_ascii_digit());
        if (word_starts || !c.is_ascii_alphanumeric()) && !slug.ends_with('-') {
            slug.push('-');
        }
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        }
        before = c;
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { &lower } else { slug };
    format!("{command}-{slug}")
}

/// What an account adds to the environment, and whether it is one of its own. Then nothing else
/// of the environment is passed on, as it could hold another sign-in.
fn account_environment(
    state: &AppState,
    settings: &Value,
    instance: &ProviderInstance,
) -> (BTreeMap<String, String>, bool) {
    let set = provider_accounts::environment(&state.config, settings, &instance.instance_id);
    let isolated = !instance.is_default || !set.is_empty();
    let mut set: BTreeMap<String, String> = set.into_iter().collect();
    if isolated {
        // Empty ones only hide what is not passed on anyway.
        set.retain(|_, value| !value.is_empty());
        for name in ["HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
            if let Some(value) = std::env::var(name).ok().filter(|value| !value.is_empty()) {
                set.entry(name.to_string()).or_insert(value);
            }
        }
    }
    (set, isolated)
}

fn commands(state: &AppState) -> Commands {
    let settings = load_settings(state);
    let program = |driver: &str, id: &str| Some(resolve_configured_binary(state, driver, id)?.0);
    let mut accounts: Vec<AccountCommand> = Vec::new();
    for instance in provider_instances::derive_provider_instances(&settings) {
        let id = instance.instance_id.as_str();
        let config = provider_instances::config_of(&settings, id).unwrap_or_default();
        let name = account_command_name(&instance, &config);
        if !instance.enabled || accounts.iter().any(|account| account.name == name) {
            continue;
        }
        let is_codex = instance.driver == "codex";
        if is_codex && provider_accounts::codex_home(&state.config, &settings, id).is_err() {
            // Without its folder it would run as the default account.
            continue;
        }
        let Some(program) = program(&instance.driver, id) else {
            continue;
        };
        let (mut environment, isolated) = account_environment(state, &settings, &instance);
        let variables = settings["providerInstances"][id]["environment"].as_array();
        let secret = |entry: &&Value| entry["sensitive"] == true || entry["valueRedacted"] == true;
        let withheld: Vec<String> = variables
            .into_iter()
            .flatten()
            .filter(secret)
            .filter_map(|entry| Some(entry["name"].as_str()?.trim().to_string()))
            // It becomes a comment in a script.
            .filter(|name| !name.is_empty() && !name.contains(char::is_control))
            .collect();
        environment.retain(|name, _| is_variable(name) && !withheld.contains(name));
        accounts.push(AccountCommand {
            name,
            program,
            environment,
            isolated,
            withheld,
        });
    }
    let claude = settings["providers"]["claudeAgent"]["enabled"] != false;
    Commands {
        claude: claude
            .then(|| program("claudeAgent", "claudeAgent"))
            .flatten(),
        accounts,
    }
}

/// Whether a shell can set a variable of this name.
fn is_variable(name: &str) -> bool {
    !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The CLI's own sign-in, run as the account, and the folder it runs in.
async fn sign_in(state: &Arc<AppState>, id: &str) -> Result<(SignIn, String), RpcError> {
    let settings = load_settings(state);
    let instance = provider_instances::derive_provider_instances(&settings)
        .into_iter()
        .find(|instance| instance.instance_id == id && instance.enabled)
        .ok_or_else(|| RpcError::new("This provider account is missing or disabled."))?;
    let driver = instance.driver.as_str();
    if driver == "opencode"
        && crate::rpc::orchestration::opencode::Account::external(&settings, id).is_some()
    {
        return Err(RpcError::new("This account uses an external OpenCode server. Authenticate on that server, then refresh status."));
    }
    let (program, _) = resolve_configured_binary(state, driver, id).ok_or_else(|| {
        RpcError::new(
            "The provider CLI was not found. Install it or check its configured binary path.",
        )
    })?;
    if driver == "codex" {
        provider_accounts::codex_home(&state.config, &settings, id).map_err(RpcError::new)?;
    }
    let (own, isolated) = account_environment(state, &settings, &instance);
    let mut environment = saint_terminal::sanitized_base_env();
    if isolated {
        environment.retain(|name, _| inherited(name));
    }
    environment.extend(own);

    let cwd = state
        .config
        .state_dir
        .join("provider-auth")
        .join(hex::encode(id));
    private_dir(&cwd).map_err(|error| RpcError::new(error.to_string()))?;
    let mut args: Vec<String> = match driver {
        "codex" => vec!["login".into()],
        "claudeAgent" | "opencode" => vec!["auth".into(), "login".into()],
        // Its first start asks.
        _ => Vec::new(),
    };
    if driver == "opencode" {
        let mut command = crate::provider_runtime::build_spawn_command(&program);
        command.env_clear().envs(&environment).current_dir(&cwd);
        let answer = crate::provider_health::probe(command, &["auth", "login", "--help"]).await;
        let answer = answer
            .ok()
            .filter(|answer| !answer.stopped)
            .ok_or_else(|| {
                RpcError::new(
                    "Unable to check OpenCode's supported sign-in options. Retry signing in.",
                )
            })?;
        let help = crate::provider_health::printed(&answer);
        if help
            .lines()
            .any(|line| line.split_whitespace().next() == Some("--standalone"))
        {
            args.push("--standalone".into());
        }
    }
    let sign_in = SignIn {
        account: id.to_string(),
        program: program.to_string_lossy().into_owned(),
        args,
        environment,
    };
    Ok((sign_in, cwd.to_string_lossy().into_owned()))
}

#[cfg(test)]
#[path = "terminals_tests.rs"]
mod tests;
