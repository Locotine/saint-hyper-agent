//! Which sign-in the CLI of a provider account uses. An account added in Settings has a folder
//! of its own, so that it can never run as, or sign in over, the default one (TypeScript
//! `claudeEnvironment.ts`, `providerProcessEnv.ts` and `codexHomePaths.ts`).

use std::path::{Path, PathBuf};

use saint_providers::generic_cli::expand_tilde;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::ServerConfig;
use crate::provider_instances::{self, config_of};

/// What picks a Claude account or its service when nothing is set for the account.
const CLAUDE_AMBIENT: [&str; 21] = [
    "ANTHROPIC_",
    "AWS_",
    "AZURE_",
    "CLAUDE_CODE_CLIENT_",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_SKIP_",
    "CLAUDE_CODE_USE_",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "CLOUDSDK_CONFIG",
    "CLOUD_ML_REGION",
    "GCLOUD_PROJECT",
    "GOOGLE_API_",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_",
    "GOOGLE_EXTERNAL_ACCOUNT_",
    "GOOGLE_TOKEN_INFO_URL",
    "IDENTITY_",
    "IMDS_ENDPOINT",
    "MSI_",
    "VERTEX_REGION_CLAUDE_",
];
const CODEX_AMBIENT: [&str; 3] = ["CODEX_ACCESS_TOKEN", "CODEX_API_KEY", "OPENAI_API_KEY"];
const ANTIGRAVITY_AMBIENT: [&str; 6] = [
    "CLOUDSDK_CONFIG",
    "GCLOUD_PROJECT",
    "GEMINI_",
    "GOOGLE_",
    "ANTIGRAVITY_API_KEY",
    "AGY_API_KEY",
];
/// OpenCode reads the key of any model provider.
const OPENCODE_AMBIENT: [&str; 6] = [
    "ANTHROPIC_",
    "AWS_",
    "AZURE_OPENAI_",
    "CLOUDSDK_CONFIG",
    "GOOGLE_",
    "OPENCODE_",
];
const KEY_SUFFIXES: [&str; 8] = [
    "_ACCESS_TOKEN",
    "_ACCOUNT_ID",
    "_API_KEY",
    "_API_TOKEN",
    "_AUTH_TOKEN",
    "_BASE_URL",
    "_BEARER_TOKEN",
    "_CLIENT_SECRET",
];

fn is_ambient(driver: &str, name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    let listed = |list: &[&str]| {
        list.iter().any(|entry| {
            if entry.ends_with('_') {
                name.starts_with(entry)
            } else {
                name == *entry
            }
        })
    };
    match driver {
        "claudeAgent" => listed(&CLAUDE_AMBIENT),
        "codex" => listed(&CODEX_AMBIENT),
        "antigravity" => listed(&ANTIGRAVITY_AMBIENT),
        "opencode" => {
            let tokens = ["GH_TOKEN", "GITHUB_TOKEN", "HF_TOKEN"];
            listed(&OPENCODE_AMBIENT)
                || tokens.contains(&&*name)
                || KEY_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        }
        _ => false,
    }
}

/// The variables Saint was started with that would sign a separate account in as another one.
pub(crate) fn ambient_sign_in(driver: &str) -> Vec<String> {
    std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| is_ambient(driver, name))
        .collect()
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn own_folder(config: &ServerConfig, kind: &str, instance_id: &str) -> PathBuf {
    let name = format!("instance-{}", hex::encode(instance_id));
    config
        .state_dir
        .join("provider-homes")
        .join(kind)
        .join(name)
}

/// Where a Claude account keeps its sign-in, settings and conversations; `None` for the one
/// `claude` uses by itself.
pub(crate) fn claude_config_dir(
    config: &ServerConfig,
    settings: &Value,
    instance_id: &str,
) -> Option<PathBuf> {
    let own = config_of(settings, instance_id).unwrap_or_default();
    let variable = |name| provider_instances::environment_value(settings, instance_id, name);
    if let Some(dir) = text(&own["configDir"]).or_else(|| text(&own["profileDir"])) {
        return Some(expand_tilde(dir));
    }
    if let Some(dir) = variable("CLAUDE_CONFIG_DIR") {
        return Some(expand_tilde(dir.trim()));
    }
    if let Some(home) = text(&own["homePath"]).map(expand_tilde) {
        let inside = home.join(".claude");
        // Earlier versions of the Rust server used the folder itself.
        let used = [".credentials.json", "projects"];
        let is_config = !inside.is_dir() && used.iter().any(|name| home.join(name).exists());
        return Some(if is_config { home } else { inside });
    }
    if let Some(home) = variable("HOME") {
        return Some(expand_tilde(home.trim()).join(".claude"));
    }
    (instance_id != "claudeAgent")
        .then(|| own_folder(config, "claude", instance_id).join(".claude"))
}

/// The home of an Antigravity or OpenCode account that is not the user's own.
fn separate_home(
    config: &ServerConfig,
    settings: &Value,
    instance_id: &str,
    driver: &str,
) -> Option<PathBuf> {
    let own = config_of(settings, instance_id).unwrap_or_default();
    if let Some(dir) = text(&own["profileDir"]) {
        return Some(expand_tilde(dir));
    }
    for name in ["HOME", "USERPROFILE"] {
        if let Some(home) = provider_instances::environment_value(settings, instance_id, name) {
            return Some(expand_tilde(home.trim()));
        }
    }
    let kind = if driver == "antigravity" {
        "gemini"
    } else {
        driver
    };
    (instance_id != driver).then(|| own_folder(config, kind, instance_id))
}

fn home_variables(home: &Path) -> Vec<(&'static str, PathBuf)> {
    let mut out = vec![
        ("HOME", home.to_path_buf()),
        ("XDG_CACHE_HOME", home.join(".cache")),
        ("XDG_CONFIG_HOME", home.join(".config")),
        ("XDG_DATA_HOME", home.join(".local").join("share")),
        ("XDG_STATE_HOME", home.join(".local").join("state")),
    ];
    if cfg!(windows) {
        out.push(("USERPROFILE", home.to_path_buf()));
        out.push(("APPDATA", home.join("AppData").join("Roaming")));
        out.push(("LOCALAPPDATA", home.join("AppData").join("Local")));
    }
    out
}

fn driver_of(settings: &Value, instance_id: &str) -> String {
    let driver = &settings["providerInstances"][instance_id]["driver"];
    let built_in = provider_instances::PROVIDER_KINDS.contains(&instance_id);
    match driver.as_str() {
        Some(driver) if !built_in => driver.to_string(),
        _ if instance_id.starts_with("codex_") => "codex".to_string(),
        _ => instance_id.to_string(),
    }
}

/// Everything a CLI needs to run as the account: the variables set for it and its folder. A
/// variable set to nothing hides the one Saint was started with.
pub(crate) fn environment(
    config: &ServerConfig,
    settings: &Value,
    instance_id: &str,
) -> Vec<(String, String)> {
    let mut out = provider_instances::environment(settings, instance_id);
    let driver = driver_of(settings, instance_id);
    let mut put = |name: &str, value: &Path, replace: bool| {
        let at = out.iter().position(|(key, _)| key == name);
        let value = value.to_string_lossy().into_owned();
        match at {
            Some(at) if replace => out[at].1 = value,
            Some(_) => {}
            None => out.push((name.to_string(), value)),
        }
    };
    let separate = match driver.as_str() {
        "claudeAgent" => {
            let dir = claude_config_dir(config, settings, instance_id);
            if let Some(dir) = &dir {
                make_private(dir);
                put("CLAUDE_CONFIG_DIR", dir, true);
            }
            let own = config_of(settings, instance_id).unwrap_or_default();
            if let Some(dir) = text(&own["secureStorageDir"]) {
                put("CLAUDE_SECURESTORAGE_CONFIG_DIR", &expand_tilde(dir), true);
            }
            dir.is_some()
        }
        "codex" => {
            // A turn says why there is none.
            if let Ok(Some(home)) = codex_home(config, settings, instance_id) {
                put("CODEX_HOME", &home, true);
                if home.starts_with(codex_overlays(config)) {
                    put("CODEX_SQLITE_HOME", &codex_source(config, settings), false);
                }
            }
            instance_id != "codex"
        }
        "antigravity" | "opencode" => {
            let home = separate_home(config, settings, instance_id, &driver);
            for (name, dir) in home.iter().flat_map(|home| home_variables(home)) {
                make_private(&dir);
                put(name, &dir, name == "HOME");
            }
            if home.is_some() && driver == "antigravity" {
                put("GEMINI_FORCE_FILE_STORAGE", Path::new("true"), true);
            }
            home.is_some()
        }
        _ => false,
    };
    if separate {
        for name in ambient_sign_in(&driver) {
            put(&name, Path::new(""), false);
        }
    }
    out
}

/// One variable of [`environment`].
pub(crate) fn environment_value(
    config: &ServerConfig,
    settings: &Value,
    instance_id: &str,
    name: &str,
) -> Option<String> {
    let all = environment(config, settings, instance_id);
    let found = all.into_iter().find(|(key, _)| key == name)?;
    Some(found.1).filter(|value| !value.trim().is_empty())
}

/// Only a new folder is made private; the rights of the user's own are theirs.
fn make_private(dir: &Path) {
    if dir.is_dir() {
        return;
    }
    if let Err(error) = saint_terminal::managed::private_dir(dir) {
        tracing::warn!(%error, "Could not create the folder of a provider account");
    }
}

fn codex_overlays(config: &ServerConfig) -> PathBuf {
    config.base_dir.join("codex-home-overlay").join("accounts")
}

/// The Codex home whose settings and conversations the other accounts share.
fn codex_source(config: &ServerConfig, settings: &Value) -> PathBuf {
    text(&settings["providers"]["codex"]["homePath"])
        .map(expand_tilde)
        .or_else(|| {
            let home = std::env::var("CODEX_HOME").ok()?;
            text(&Value::String(home)).map(expand_tilde)
        })
        .unwrap_or_else(|| config.home_dir.join(".codex"))
}

/// Every home Codex may write to, for its accounts that are on.
pub(crate) fn codex_homes(config: &ServerConfig, settings: &Value) -> Vec<PathBuf> {
    let profiles = settings["providerInstances"]
        .as_object()
        .into_iter()
        .flatten();
    let profiles = profiles.filter(|(_, profile)| profile["driver"] == "codex");
    let accounts = settings["providers"]["codex"]["accounts"].as_array();
    let accounts = accounts.into_iter().flatten();
    let accounts = accounts.filter_map(|account| account["id"].as_str());
    let ids = ["codex".to_string()]
        .into_iter()
        .chain(profiles.map(|(id, _)| id.clone()))
        .chain(accounts.map(provider_instances::codex_account_instance_id));
    let homes = ids.filter_map(|id| codex_home(config, settings, &id).ok());
    homes
        .map(|home| home.unwrap_or_else(|| codex_source(config, settings)))
        .collect()
}

/// The `CODEX_HOME` of an account; `None` for the one `codex` uses by itself.
pub(crate) fn codex_home(
    config: &ServerConfig,
    settings: &Value,
    instance: &str,
) -> Result<Option<PathBuf>, String> {
    let provider = &settings["providers"]["codex"];
    let profile = &settings["providerInstances"][instance];
    let own = &profile["config"];
    let path = |value: &Value| text(value).map(expand_tilde);
    if own["enabled"] == false
        || profile["enabled"] == false
        || (profile["enabled"].is_null() && provider["enabled"] == false)
    {
        return Err("Codex is disabled.".into());
    }
    if !profile["driver"].is_null() && profile["driver"] != "codex" {
        return Err("Invalid Codex instance.".into());
    }
    let from_environment = provider_instances::environment_value(settings, instance, "CODEX_HOME");
    let chosen = path(&own["homePath"])
        .or_else(|| path(&own["profileDir"]))
        .or_else(|| from_environment.map(|home| expand_tilde(home.trim())));
    if chosen.is_some() {
        return Ok(chosen);
    }
    let account_id = if instance == "codex" {
        text(&provider["selectedAccountId"]).or(Some("default"))
    } else {
        text(&own["accountId"]).or_else(|| instance.strip_prefix("codex_"))
    };
    if instance == "codex"
        && account_id == Some("default")
        && text(&own["shadowHomePath"]).is_none()
    {
        return Ok(path(&provider["homePath"]));
    }
    let account = provider["accounts"].as_array().and_then(|accounts| {
        accounts.iter().find(|account| {
            // An id with other characters is part of its instance id only as a hash.
            account["id"].as_str().is_some_and(|id| {
                Some(id) == account_id
                    || provider_instances::codex_account_instance_id(id) == instance
            })
        })
    });
    // A missing account must never silently run against the default login.
    if account.is_none() && profile["driver"] != "codex" {
        return Err("Unknown Codex account.".into());
    }
    let account = account.unwrap_or(&Value::Null);
    if account["enabled"] == false {
        return Err("Codex account is disabled.".into());
    }
    if let Some(home) = path(&account["homePath"]) {
        return Ok(Some(home));
    }
    let shadow = path(&own["shadowHomePath"]).or_else(|| path(&account["shadowHomePath"]));
    let id = text(&own["accountId"])
        .or_else(|| text(&account["id"]))
        .or_else(|| shadow.is_none().then_some(instance));
    let source = codex_source(config, settings);
    let home = codex_overlays(config).join(overlay_name(id, &source, shadow.as_deref()));
    link_codex_home(&source, &home, shadow.as_deref())
        .map_err(|error| format!("Could not prepare the folder of this Codex account: {error}"))?;
    Ok(Some(home))
}

/// TypeScript `resolveCodexHomeOverlayAccountSegment`, so that its sign-ins are found again.
fn overlay_name(id: Option<&str>, source: &Path, shadow: Option<&Path>) -> String {
    let mut label = String::new();
    for c in id.unwrap_or("shadow").chars() {
        let kept = c.is_ascii_alphanumeric() || c == '_' || c == '-';
        if kept {
            label.push(c);
        } else if !label.ends_with('-') {
            label.push('-');
        }
    }
    label.truncate(32);
    let mut hash = Sha256::new();
    hash.update(id.unwrap_or_default());
    hash.update([0]);
    hash.update(source.to_string_lossy().as_bytes());
    hash.update([0]);
    hash.update(
        shadow
            .map(Path::to_string_lossy)
            .unwrap_or_default()
            .as_bytes(),
    );
    format!("{label}-{}", &hex::encode(hash.finalize())[..12])
}

/// Fills an account's folder: conversations, skills and settings are those of `source`, the
/// sign-in is its own, or the one in `shadow`.
fn link_codex_home(source: &Path, home: &Path, shadow: Option<&Path>) -> std::io::Result<()> {
    use saint_terminal::managed::{private_dir, write_private};
    if shadow.is_some_and(|shadow| shadow == source) {
        return Err(std::io::Error::other(
            "its shadow home must be different from CODEX_HOME",
        ));
    }
    for dir in ["sessions", "archived_sessions"] {
        std::fs::create_dir_all(source.join(dir))?;
    }
    for file in ["history.jsonl", "session_index.jsonl"] {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true).open(source.join(file))?;
    }
    private_dir(home)?;
    for entry in std::fs::read_dir(source)?.flatten() {
        let name = entry.file_name();
        let own = name.to_string_lossy();
        let database = [".sqlite", ".sqlite-wal", ".sqlite-shm", ".sqlite-journal"];
        // Two processes must open a database by the same path; CODEX_SQLITE_HOME names it.
        if ["auth.json", "models_cache.json", "config.toml", "tmp"].contains(&&*own)
            || own.starts_with(".saint")
            || own.starts_with("saint-")
            || database.iter().any(|end| own.ends_with(end))
        {
            continue;
        }
        link(&entry.path(), &home.join(&name))?;
    }
    // A copy: Codex replaces this file when it saves, which would end the link.
    let settings = std::fs::read_to_string(source.join("config.toml")).unwrap_or_default();
    let copy = home.join("config.toml");
    if std::fs::read_to_string(&copy).ok().as_deref() != Some(&*settings) {
        write_private(&copy, &settings, false)?;
    }
    let sign_in = home.join("auth.json");
    if let Some(shadow) = shadow {
        private_dir_if_missing(shadow)?;
        link(&shadow.join("auth.json"), &sign_in)?;
    } else if sign_in.is_symlink() {
        return Err(std::io::Error::other(
            "its auth.json is a link to another one",
        ));
    }
    Ok(())
}

fn private_dir_if_missing(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    saint_terminal::managed::private_dir(dir)
}

/// Makes `at` lead to `target`. Something else that is already there stays.
fn link(target: &Path, at: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(at) {
        Ok(found) if !found.is_symlink() => return Ok(()),
        Ok(_) if std::fs::read_link(at).is_ok_and(|to| to == target) => return Ok(()),
        Ok(_) => std::fs::remove_file(at)?,
        Err(_) => {}
    }
    match make_link(target, at) {
        // Another turn of the account linked it first.
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        other => other,
    }
}

#[cfg(unix)]
fn make_link(target: &Path, at: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}

/// Windows lets only some users make symbolic links; junctions and hard links need no right.
#[cfg(windows)]
fn make_link(target: &Path, at: &Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    if !target.is_dir() {
        return std::os::windows::fs::symlink_file(target, at)
            .or_else(|_| std::fs::hard_link(target, at));
    }
    std::os::windows::fs::symlink_dir(target, at).or_else(|error| {
        let made = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .args([at, target])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            // CREATE_NO_WINDOW
            .creation_flags(0x0800_0000)
            .status()?;
        if made.success() {
            Ok(())
        } else {
            Err(error)
        }
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::rpc::server_and_provider::tests::isolated_state;
    use serde_json::json;
    use std::fs;

    #[tokio::test]
    async fn an_account_without_a_folder_gets_one_of_its_own() {
        let (state, root) = isolated_state();
        let settings = json!({ "providerInstances": {
            "claude_two": { "driver": "claudeAgent" },
            "agy_two": { "driver": "antigravity" },
            "oc_two": { "driver": "opencode", "environment": [{ "name": "HOME", "value": root.join("h") }] },
        }});
        let value = |id: &str, name: &str| environment_value(&state.config, &settings, id, name);
        let homes = state.config.state_dir.join("provider-homes");
        for id in ["claudeAgent", "antigravity", "opencode", "codex"] {
            assert_eq!(environment(&state.config, &settings, id), [], "{id}");
        }
        let claude = value("claude_two", "CLAUDE_CONFIG_DIR").unwrap();
        assert!(
            Path::new(&claude).starts_with(homes.join("claude")),
            "{claude}"
        );
        assert!(Path::new(&claude).is_dir());
        let agy = value("agy_two", "HOME").unwrap();
        assert!(Path::new(&agy).starts_with(homes.join("gemini")), "{agy}");
        assert_eq!(
            value("agy_two", "GEMINI_FORCE_FILE_STORAGE").unwrap(),
            "true"
        );
        let data = root.join("h/.local/share");
        assert_eq!(
            value("oc_two", "XDG_DATA_HOME").unwrap(),
            data.to_string_lossy()
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_separate_account_does_not_take_the_sign_in_saint_was_started_with() {
        for (driver, name, hidden) in [
            ("claudeAgent", "ANTHROPIC_API_KEY", true),
            ("claudeAgent", "CLAUDE_CODE_OAUTH_TOKEN", true),
            ("claudeAgent", "OPENAI_API_KEY", false),
            ("codex", "OPENAI_API_KEY", true),
            ("codex", "PATH", false),
            ("antigravity", "GEMINI_API_KEY", true),
            ("opencode", "MISTRAL_API_KEY", true),
            ("opencode", "HOME", false),
        ] {
            assert_eq!(is_ambient(driver, name), hidden, "{driver} {name}");
        }
    }

    #[tokio::test]
    async fn codex_accounts_share_conversations_but_not_the_sign_in() {
        let (state, root) = isolated_state();
        let (base, shadow) = (root.join("base"), root.join("shadow"));
        fs::create_dir_all(&base).unwrap();
        for (name, text) in [
            ("auth.json", "base"),
            ("config.toml", "x = 1"),
            ("state_5.sqlite", ""),
        ] {
            fs::write(base.join(name), text).unwrap();
        }
        let settings = json!({ "providers": { "codex": {
            "homePath": base, "selectedAccountId": "set",
            "accounts": [
                { "id": "set", "homePath": root.join("set") },
                { "id": "own" },
                { "id": "shadow", "shadowHomePath": shadow },
                { "id": "same", "shadowHomePath": base },
            ],
        }}});
        let home = |id: &str| codex_home(&state.config, &settings, id);
        for id in ["codex", "codex_set"] {
            assert_eq!(home(id), Ok(Some(root.join("set"))));
        }
        assert!(home("codex_missing").is_err());
        assert!(home("codex_same")
            .unwrap_err()
            .contains("must be different"));

        let own = home("codex_own").unwrap().unwrap();
        assert!(own.starts_with(codex_overlays(&state.config)));
        assert_eq!(
            fs::read_link(own.join("sessions")).unwrap(),
            base.join("sessions")
        );
        assert_eq!(
            fs::read_to_string(own.join("config.toml")).unwrap(),
            "x = 1"
        );
        assert!(!own.join("auth.json").exists());
        assert!(!own.join("state_5.sqlite").exists());
        let sqlite = environment_value(&state.config, &settings, "codex_own", "CODEX_SQLITE_HOME");
        assert_eq!(sqlite.unwrap(), base.to_string_lossy());
        // Signed in, and settings changed since.
        fs::write(own.join("auth.json"), "own").unwrap();
        fs::write(base.join("config.toml"), "x = 2").unwrap();
        assert_eq!(home("codex_own"), Ok(Some(own.clone())));
        assert_eq!(fs::read_to_string(own.join("auth.json")).unwrap(), "own");
        assert_eq!(
            fs::read_to_string(own.join("config.toml")).unwrap(),
            "x = 2"
        );

        let shadowed = home("codex_shadow").unwrap().unwrap();
        fs::write(shadow.join("auth.json"), "shadow").unwrap();
        assert_eq!(
            fs::read_to_string(shadowed.join("auth.json")).unwrap(),
            "shadow"
        );
        assert_eq!(fs::read_to_string(base.join("auth.json")).unwrap(), "base");
        let _ = fs::remove_dir_all(root);
    }
}
