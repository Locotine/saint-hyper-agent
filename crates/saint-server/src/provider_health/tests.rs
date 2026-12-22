#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::rpc::server_and_provider::{save_settings, tests::isolated_state};

struct Host {
    state: std::sync::Arc<AppState>,
    root: PathBuf,
    settings: Value,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Host {
    /// Every provider off, so no CLI of this machine is started.
    fn new() -> Self {
        let (state, root) = isolated_state();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::create_dir_all(&state.config.state_dir).unwrap();
        let settings = json!({ "providers": {
            "codex": { "enabled": false },
            "claudeAgent": { "enabled": false },
            "antigravity": { "enabled": false },
            "opencode": { "enabled": false },
        }, "providerInstances": {} });
        Self {
            state,
            root,
            settings,
        }
    }

    fn cli(&self, name: &str, body: &str) -> String {
        let path = self.root.join("bin").join(name);
        // Written by another process: a test that forks while this one holds the file open for
        // writing would make it "busy" to run.
        let written = std::process::Command::new("sh")
            .args([
                "-c",
                "mkdir -p \"$(dirname \"$0\")\" && printf %s \"$1\" > \"$0\"",
            ])
            .args([path.as_os_str(), format!("#!/bin/sh\n{body}").as_ref()])
            .status()
            .unwrap();
        assert!(written.success());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn turn_on(&mut self, provider: &str, config: Value) {
        self.settings["providers"][provider] = config;
        self.settings["providers"][provider]["enabled"] = json!(true);
    }

    fn save(&self) {
        save_settings(&self.state, &self.settings).unwrap();
    }

    fn check(&self, previous: Option<&Value>) -> Value {
        self.save();
        check_all(&self.state, &self.settings, previous)
    }

    fn status(&self, instance_id: &str) -> Value {
        find(&self.check(None), instance_id)
    }
}

fn find(statuses: &Value, instance_id: &str) -> Value {
    let mut statuses = statuses.as_array().unwrap().iter();
    statuses
        .find(|status| status["instanceId"] == instance_id)
        .unwrap_or_else(|| panic!("no status of {instance_id}"))
        .clone()
}

/// Signed in only where its home holds a login.
const CODEX: &str = r#"case "$*" in
--version) echo "codex-cli 0.150.0";;
*"login status") if [ -f "$CODEX_HOME/auth.json" ]; then echo "Logged in using ChatGPT" >&2; else echo "Not logged in" >&2; exit 1; fi;;
esac
"#;

#[tokio::test]
async fn each_codex_account_answers_for_its_own_home() {
    let mut host = Host::new();
    let homes = ["base", "work", "team"].map(|name| host.root.join(name));
    for home in &homes {
        std::fs::create_dir_all(home).unwrap();
    }
    std::fs::write(homes[0].join("auth.json"), "{}").unwrap();
    std::fs::write(homes[2].join("config.toml"), "model_provider = 'azure'").unwrap();
    let codex = host.cli("codex", CODEX);
    host.turn_on(
        "codex",
        json!({ "binaryPath": codex, "homePath": homes[0], "accounts": [
            { "id": "work", "label": "Work", "homePath": homes[1] },
            { "id": "a team", "label": "Team", "homePath": homes[2] },
        ] }),
    );
    let statuses = host.check(None);
    let base = find(&statuses, "codex");
    assert_eq!(base["authStatus"], "authenticated");
    assert_eq!(base["authLabel"], "ChatGPT OAuth");
    assert_eq!(base["version"], "0.150.0");
    assert_eq!(base["voiceTranscriptionAvailable"], true);
    assert_eq!(base["supportsAutoRuntimeMode"], true);
    assert_eq!(base["autoRuntimeModeBinaryPath"], codex);

    // The default account's login is not theirs.
    let work = find(&statuses, "codex_work");
    assert_eq!(work["displayName"], "Work");
    assert_eq!(work["authStatus"], "unauthenticated");
    assert_eq!(work["status"], "error");
    assert_eq!(work["available"], true);

    // Another model service has a sign-in of its own.
    let team = provider_instances::codex_account_instance_id("a team");
    let team = find(&statuses, &team);
    assert_eq!(team["status"], "ready");
    assert_eq!(team["authStatus"], "unknown");
}

#[tokio::test]
async fn versions_decide_what_a_cli_can_do() {
    let mut host = Host::new();
    for (printed, status, auto) in [
        ("codex-cli 0.104.9", "error", Value::Null),
        ("codex-cli unknown", "error", Value::Null),
        ("codex-cli 0.123.0", "ready", json!(false)),
        ("codex-cli 0.124.0", "ready", json!(true)),
    ] {
        let name = format!("codex-{}", printed.replace(' ', "-"));
        let codex = host.cli(&name, &format!("echo '{printed}'"));
        host.turn_on(
            "codex",
            json!({ "binaryPath": codex, "homePath": host.root }),
        );
        let found = host.status("codex");
        assert_eq!(found["status"], status, "{printed}: {found}");
        assert_eq!(found["available"], status == "ready", "{printed}");
        assert_eq!(found["supportsAutoRuntimeMode"], auto, "{printed}");
    }
    for (version, status, auto) in [
        ("1.0.11", "error", Value::Null),
        ("1.5.3", "ready", json!(false)),
        ("1.5.4", "ready", json!(true)),
    ] {
        let body =
            format!("case $1 in --version) echo {version};; models) echo 'Gemini X (High)';; esac");
        let agy = host.cli(&format!("agy-{version}"), &body);
        host.turn_on("antigravity", json!({ "binaryPath": agy }));
        let found = host.status("antigravity");
        assert_eq!(found["status"], status, "{found}");
        assert_eq!(found["supportsAutoRuntimeMode"], auto, "{found}");
        if status == "ready" {
            assert_eq!(found["authStatus"], "authenticated");
            assert_eq!(found["models"][0]["slug"], "Gemini X");
        }
    }
    let broken = host.cli("opencode", "echo 'no such library' >&2; exit 127");
    host.turn_on("opencode", json!({ "binaryPath": broken }));
    let found = host.status("opencode");
    assert_eq!(found["available"], false);
    assert_eq!(
        found["message"],
        "OpenCode CLI is installed but failed to run. no such library"
    );
}

#[tokio::test]
async fn claude_accounts_use_their_own_home_and_variables() {
    let mut host = Host::new();
    let claude = host.cli(
        "claude",
        r#"[ "$1" = --version ] && { echo "2.1.110 (Claude Code)"; exit; }
read -r _line
printf '{"type":"control_response","response":{"subtype":"success","request_id":"saint-discovery-initialize","response":{"account":{"tokenSource":"%s"}}}}\n' "$(cat "$CLAUDE_CONFIG_DIR/source")"
sleep 30
"#,
    );
    let homes = ["file", "keyring", "out"].map(|name| host.root.join(name));
    for home in &homes {
        std::fs::create_dir_all(home).unwrap();
    }
    let login =
        json!({ "claudeAiOauth": { "accessToken": "a", "refreshToken": "r", "expiresAt": 1 } });
    std::fs::write(homes[0].join(".credentials.json"), login.to_string()).unwrap();
    std::fs::write(homes[1].join("source"), "claude.ai").unwrap();
    std::fs::write(homes[2].join("source"), "none").unwrap();
    // Expired and unable to renew itself.
    let login = json!({ "claudeAiOauth": { "accessToken": "a", "expiresAt": 1 } });
    std::fs::write(homes[2].join(".credentials.json"), login.to_string()).unwrap();
    host.turn_on(
        "claudeAgent",
        json!({ "binaryPath": claude, "homePath": homes[0] }),
    );
    host.settings["providerInstances"] = json!({
        "keyring": { "driver": "claudeAgent", "config": { "homePath": homes[1] } },
        "out": { "driver": "claudeAgent", "config": { "homePath": homes[2] } },
        "bedrock": { "driver": "claudeAgent", "config": { "homePath": homes[2] },
            "environment": [{ "name": "CLAUDE_CODE_USE_BEDROCK", "value": "1" }] },
        "off": { "driver": "claudeAgent", "enabled": false },
    });
    let statuses = host.check(None);
    let main = find(&statuses, "claudeAgent");
    assert_eq!(main["authLabel"], "Claude subscription");
    assert_eq!(main["supportsAutoRuntimeMode"], false);
    if std::env::var_os("ANTHROPIC_API_KEY").is_none()
        && std::env::var_os("CLAUDE_CODE_OAUTH_TOKEN").is_none()
    {
        assert_eq!(find(&statuses, "keyring")["authStatus"], "authenticated");
        assert_eq!(find(&statuses, "out")["authStatus"], "unauthenticated");
    }
    assert_eq!(find(&statuses, "bedrock")["authStatus"], "authenticated");
    let off = find(&statuses, "off");
    assert_eq!(off["available"], false);
    assert_eq!(off["version"], Value::Null);
}

#[tokio::test]
async fn an_external_opencode_server_needs_no_cli() {
    let mut host = Host::new();
    let config =
        json!({ "binaryPath": "/nowhere/opencode", "serverUrl": "http://me:secret@host:1/" });
    host.turn_on("opencode", config);
    let found = host.status("opencode");
    assert_eq!(found["status"], "ready");
    assert_eq!(
        found["message"],
        "OpenCode will use the configured server at http://host:1/."
    );
    assert!(resolve_configured_binary(&host.state, "opencode", "opencode").is_some());
    host.settings["providers"]["opencode"]["serverUrl"] = json!("host");
    assert_eq!(host.status("opencode")["available"], false);
}

#[test]
fn a_slow_probe_keeps_only_the_same_working_account() {
    let known = json!([{ "driver": "codex", "instanceId": "codex", "binary": "codex", "displayName": "Codex", "available": true, "status": "ready" }]);
    let mut now = known[0].clone();
    now["status"] = json!("error");
    assert_eq!(known_good(Some(&known), &now), Some(known[0].clone()));
    let was_broken = json!([now]);
    assert_eq!(known_good(Some(&was_broken), &now), None);
    now["binary"] = json!("/other/codex");
    assert_eq!(known_good(Some(&known), &now), None);
    assert_eq!(known_good(None, &now), None);
}

/// An OpenCode whose `upgrade` runs `upgrade`, and answers with the version in `version`.
async fn updating(upgrade: &str) -> Host {
    let mut host = Host::new();
    let dir = host.root.join("bin/.opencode/bin");
    let version = host.root.join("version");
    std::fs::write(&version, "1.0.0").unwrap();
    let body = format!(
        "version='{}'\ncase $1 in --version) cat \"$version\";; upgrade) {upgrade};; esac",
        version.display()
    );
    let opencode = host.cli(".opencode/bin/opencode", &body);
    assert!(Path::new(&opencode).starts_with(dir));
    host.turn_on("opencode", json!({ "binaryPath": opencode }));
    host.save();
    host.state
        .provider_updates
        .set_latest("opencode-ai", "1.1.0");
    let statuses = crate::rpc::server_and_provider::refresh_provider_statuses(&host.state).await;
    let found = find(&statuses.unwrap(), "opencode");
    assert_eq!(
        found["versionAdvisory"]["status"], "behind_latest",
        "{found}"
    );
    assert_eq!(found["versionAdvisory"]["latestVersion"], "1.1.0");
    assert_eq!(found["versionAdvisory"]["canUpdate"], true);
    host
}

async fn update(host: &Host) -> Value {
    let answer = updates::update(&host.state, &json!({ "provider": "opencode" })).await;
    find(&answer.unwrap()["providers"], "opencode")
}

#[tokio::test]
async fn an_update_reports_what_became_of_it() {
    let host = updating("read -r _ || echo done; printf 1.1.0 > \"$version\"").await;
    let found = update(&host).await;
    assert_eq!(found["version"], "1.1.0");
    assert_eq!(found["versionAdvisory"]["status"], "current");
    assert_eq!(found["updateState"]["status"], "succeeded");
    assert_eq!(found["updateState"]["output"], "done");

    let host = updating("true").await;
    let state = &update(&host).await["updateState"];
    assert_eq!(state["status"], "unchanged");
    assert!(state["message"]
        .as_str()
        .unwrap()
        .contains("installed 1.0.0, latest 1.1.0"));

    let host = updating("echo no space >&2; exit 3").await;
    let state = &update(&host).await["updateState"];
    assert_eq!(state["message"], "Update command exited with code 3.");
    assert_eq!(state["output"], "no space");
}

#[tokio::test]
async fn turning_a_provider_off_stops_its_update() {
    let mut host = updating("touch \"$version.started\"; sleep 60").await;
    let started = host.root.join("version.started");
    let state = host.state.clone();
    let running =
        tokio::spawn(
            async move { updates::update(&state, &json!({ "provider": "opencode" })).await },
        );
    while !started.exists() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let again = updates::update(&host.state, &json!({ "provider": "opencode" })).await;
    assert!(again.is_err());
    host.settings["providers"]["opencode"]["enabled"] = json!(false);
    host.save();
    let finished = tokio::time::timeout(Duration::from_secs(20), running).await;
    let answer = finished.expect("the update was stopped").unwrap().unwrap();
    let found = find(&answer["providers"], "opencode");
    assert_eq!(found["enabled"], false);
    assert_eq!(
        found["updateState"]["message"],
        "Update stopped because the provider was disabled."
    );
    for payload in [
        json!({ "provider": "opencode" }),
        json!({ "provider": "codex", "instanceId": "gone" }),
    ] {
        assert!(updates::update(&host.state, &payload).await.is_err());
    }
}

#[tokio::test]
async fn update_checks_can_be_turned_off() {
    let mut host = updating("true").await;
    host.settings["enableProviderUpdateChecks"] = json!(false);
    let mut statuses = host.check(None);
    let updates = &host.state.provider_updates;
    updates.describe(&host.state, &host.settings, &mut statuses);
    let found = find(&statuses, "opencode");
    assert_eq!(found["versionAdvisory"]["status"], "unknown");
    assert_eq!(found["versionAdvisory"]["canUpdate"], false);
}
