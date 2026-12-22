//! Background compaction: preparing a shorter history before the context window is full.
//! Codex does it itself when asked. For Claude see `rpc/orchestration/claude_compaction.rs`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, SystemTime},
};

use crate::{
    provider_health::versions, provider_runtime::build_spawn_command,
    rpc::server_and_provider::load_settings, AppState,
};

const MINIMUM_CODEX: &str = "0.169.0";
const VERSION_LIMIT: Duration = Duration::from_secs(4);

pub(crate) fn enabled(state: &AppState) -> bool {
    load_settings(state)["backgroundCompactionEnabled"] == true
}

/// The version of a CLI, asked again only after the file changes.
async fn cli_version(binary: &Path) -> Option<String> {
    type Known = HashMap<PathBuf, (SystemTime, String)>;
    static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Mutex::default);
    let known = || KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let changed = std::fs::metadata(binary).ok()?.modified().ok()?;
    let found = known().get(binary).cloned();
    if let Some((_, version)) = found.filter(|(at, _)| *at == changed) {
        return Some(version);
    }
    let mut command = build_spawn_command(binary);
    command.arg("--version");
    let limit = tokio::time::sleep(VERSION_LIMIT);
    let printed = crate::bounded_command::run(command, limit, 4096)
        .await
        .ok()?;
    let version = versions::find(&printed.stdout).filter(|_| printed.code == Some(0))?;
    known().insert(binary.to_path_buf(), (changed, version.clone()));
    Some(version)
}

/// Whether the user's `config.toml` leaves async compaction to Saint. An override would beat
/// their choice, also when that is `false`.
fn codex_leaves_it_open(config: &str) -> bool {
    let Ok(root) = config.parse::<toml_edit::DocumentMut>() else {
        return false;
    };
    let sets = |table: &toml_edit::Table| {
        let features = table
            .get("features")
            .and_then(|features| features.as_table_like());
        features.is_some_and(|features| features.contains_key("async_compaction"))
    };
    let profile = match root.get("profile") {
        None => None,
        Some(name) => {
            let profile = name
                .as_str()
                .and_then(|name| root.get("profiles")?.get(name));
            match profile.and_then(|profile| profile.as_table_like()) {
                Some(profile) => profile.get("features"),
                None => return false,
            }
        }
    };
    let in_profile = profile
        .and_then(|features| features.as_table_like())
        .is_some_and(|features| features.contains_key("async_compaction"));
    !sets(&root) && !in_profile
}

/// Arguments that make Codex compact in the background, when the user turned that on.
pub(crate) async fn codex_args(
    state: &AppState,
    binary: &Path,
    home: &Path,
) -> &'static [&'static str] {
    if !enabled(state) {
        return &[];
    }
    let config = match std::fs::read_to_string(home.join("config.toml")) {
        Ok(config) => config,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return &[],
    };
    if codex_leaves_it_open(&config)
        && versions::at_least(cli_version(binary).await.as_deref(), MINIMUM_CODEX)
    {
        &["--config", "features.async_compaction=true"]
    } else {
        &[]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_codex_user_who_chose_is_left_alone() {
        for open in [
            "",
            "model = \"x\"\n[features]\nother = true\n",
            "profile = \"a\"\n[profiles.a]\nmodel = \"x\"\n[profiles.b.features]\nasync_compaction = false\n",
        ] {
            assert!(codex_leaves_it_open(open), "{open}");
        }
        for chosen in [
            "[features]\nasync_compaction = false\n",
            "features = { async_compaction = true }\n",
            "features.async_compaction = false\n",
            "profile = \"a\"\n[profiles.a.features]\nasync_compaction = false\n",
            "profile = \"missing\"\n",
            "not toml",
        ] {
            assert!(!codex_leaves_it_open(chosen), "{chosen}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn codex_is_asked_only_when_turned_on_and_new_enough() {
        use std::os::unix::fs::PermissionsExt;
        let (state, home) = crate::rpc::server_and_provider::tests::isolated_state();
        std::fs::create_dir_all(&home).unwrap();
        let codex = |name: &str, version: &str| {
            let file = home.join(name);
            std::fs::write(&file, format!("#!/bin/sh\necho codex-cli {version}\n")).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
            file
        };
        let (old, new) = (codex("old", "0.168.9"), codex("new", "0.169.0"));
        // Another test may fork while a script is still open for writing.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(codex_args(&state, &new, &home).await.is_empty());
        let mut settings = load_settings(&state);
        settings["backgroundCompactionEnabled"] = true.into();
        crate::rpc::server_and_provider::save_settings(&state, &settings).unwrap();
        assert_eq!(
            codex_args(&state, &new, &home).await[1],
            "features.async_compaction=true"
        );
        assert!(codex_args(&state, &old, &home).await.is_empty());
        let _ = std::fs::remove_dir_all(home);
    }
}
