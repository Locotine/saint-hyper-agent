#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use super::*;
use crate::rpc::server_and_provider::{save_settings, tests::isolated_state};

fn cli(path: &Path, body: &str) {
    // Written by another process, so that a test forking meanwhile cannot make it "busy".
    let written = std::process::Command::new("sh")
        .args([
            "-c",
            "mkdir -p \"$(dirname \"$0\")\" && printf %s \"$1\" > \"$0\"",
        ])
        .arg(path)
        .arg(format!("#!/bin/sh\n{body}"))
        .status()
        .unwrap();
    assert!(written.success());
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

async fn written(path: &Path) -> String {
    for _ in 0..200 {
        match std::fs::read_to_string(path) {
            Ok(text) if text.ends_with('\n') => return text,
            _ => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    panic!("{} was not written", path.display());
}

#[test]
fn account_commands_are_named_as_settings_shows_them() {
    let settings = json!({ "providerInstances": {
        "codex_workTeam": { "driver": "codex" },
        "claudeAgent_home": { "driver": "claudeAgent" },
        "mine": { "driver": "claudeAgent", "config": { "cliAlias": "cc" } },
        "bad": { "driver": "claudeAgent", "config": { "cliAlias": "codex" } },
    }});
    let instances = provider_instances::derive_provider_instances(&settings);
    let name = |id: &str| {
        let instance = instances.iter().find(|it| it.instance_id == id).unwrap();
        let config = provider_instances::config_of(&settings, id).unwrap_or_default();
        account_command_name(instance, &config)
    };
    assert_eq!(name("codex"), "codex-default");
    assert_eq!(name("codex_workTeam"), "codex-work-team");
    assert_eq!(name("claudeAgent_home"), "claude-home");
    assert_eq!(name("mine"), "cc");
    assert_eq!(name("bad"), "claude-bad");
}

#[tokio::test(flavor = "multi_thread")]
async fn signing_in_runs_the_cli_as_that_account() {
    let (state, root) = isolated_state();
    std::fs::create_dir_all(&state.config.state_dir).unwrap();
    let claude = root.join("bin/claude");
    cli(
        &claude,
        "echo \"$CLAUDE_CONFIG_DIR|$*|$SECRET\" > \"$CLAUDE_CONFIG_DIR/seen\"\nsleep 30\n",
    );
    let two = json!({ "driver": "claudeAgent", "config": { "binaryPath": claude },
        "environment": [{ "name": "SECRET", "value": "its own" }] });
    let settings = json!({ "providers": { "opencode": { "serverUrl": "http://host:1" } },
        "providerInstances": { "two": two, "off": { "driver": "claudeAgent", "enabled": false } } });
    save_settings(&state, &settings).unwrap();

    let open = |account: &str| json!({ "threadId": "auth", "cwd": "/", "providerAuthInstanceId": account });
    for (account, message) in [
        ("off", "This provider account is missing or disabled."),
        ("nobody", "This provider account is missing or disabled."),
        ("opencode", "This account uses an external OpenCode server."),
    ] {
        let error = handle(&state, "terminal.open", &open(account), None)
            .await
            .unwrap_err();
        assert!(error.message.starts_with(message), "{}", error.message);
    }
    let opened = handle(&state, "terminal.open", &open("two"), None)
        .await
        .unwrap();
    let folder = state
        .config
        .state_dir
        .join("provider-auth")
        .join(hex::encode("two"));
    assert_eq!(opened["cwd"], json!(folder));
    let config = provider_accounts::claude_config_dir(&state.config, &load_settings(&state), "two");
    let config = config.unwrap();
    let seen = written(&config.join("seen")).await;
    assert_eq!(seen, format!("{}|auth login|its own\n", config.display()));

    let close = json!({ "threadId": "auth", "deleteHistory": true });
    handle(&state, "terminal.close", &close, None)
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_terminal_is_named_in_the_error() {
    let (state, root) = isolated_state();
    std::fs::create_dir_all(&root).unwrap();
    let open = json!({ "threadId": "t", "cwd": root, "shell": "/bin/sh" });
    handle(&state, "terminal.open", &open, None).await.unwrap();
    let marker = root.join("started");
    let data = format!("echo > {}; sleep 30\r", marker.display());
    handle(
        &state,
        "terminal.write",
        &json!({ "threadId": "t", "data": data }),
        None,
    )
    .await
    .unwrap();
    written(&marker).await;
    let close = json!({ "threadId": "t", "terminalId": "default", "onlyIfIdle": true });
    let error = handle(&state, "terminal.close", &close, None)
        .await
        .unwrap_err();
    assert_eq!(error.code.as_deref(), Some("TERMINAL_BUSY"));
    handle(&state, "terminal.close", &json!({ "threadId": "t" }), None)
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(root);
}
