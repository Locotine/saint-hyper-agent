//! OpenCode turns against a fake `opencode` that records what it was given.

use serde_json::{json, Value};

use super::claude_live::tests::{provider_fixture, Fixture};

const FAKE_OPENCODE: &str = r#"#!/bin/sh
case "$1" in run) ;; *) exit 0 ;; esac
{
  printf '%s\n' "args $*"
  printf '%s\n' "key $SAINT_SELF_HOSTED_API_KEY"
  printf '%s\n' "config $OPENCODE_CONFIG_CONTENT"
  printf '%s\n' "mine $MINE"
} > "$0.given"
echo done
"#;

fn opencode(model: &str, account: Value) -> Fixture {
    let f = provider_fixture("opencode", model, FAKE_OPENCODE, "full-access");
    let path = &f.state.config.settings_path;
    let mut settings: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    settings["providerInstances"]["opencode"] = account;
    std::fs::write(path, settings.to_string()).unwrap();
    f
}

async fn turn(f: &Fixture) -> Value {
    f.send("hello", json!({})).await;
    f.wait("the turn", |f| !f.payloads("turn.completed").is_empty())
        .await;
    f.payloads("turn.completed").pop().unwrap()
}

/// The arguments and variables the last `opencode run` had.
fn given(f: &Fixture) -> String {
    std::fs::read_to_string(format!("{}.given", f.cli.display())).unwrap()
}

fn account(url: &str) -> Value {
    json!({
        "driver": "opencode",
        "environment": [{ "name": "MINE", "value": "yes" }],
        "config": { "selfHostedUrl": url, "selfHostedApiKey": "test-only" },
    })
}

#[tokio::test]
async fn a_self_hosted_model_runs_on_the_accounts_server() {
    let f = opencode(
        "self-hosted/Qwen/Qwen4-32B",
        account("http://10.0.0.5:8000"),
    );
    turn(&f).await;
    let got = given(&f);
    assert!(got.contains("--model self-hosted/Qwen/Qwen4-32B"), "{got}");
    assert!(got.contains("key test-only"));
    assert!(got.contains(r#""baseURL":"http://10.0.0.5:8000/v1""#));
    assert!(got.contains("mine yes"));
}

#[tokio::test]
async fn other_models_never_see_the_self_hosted_key() {
    let f = opencode("anthropic/claude", account("http://10.0.0.5:8000"));
    turn(&f).await;
    let got = given(&f);
    assert!(got.contains("--model anthropic/claude"), "{got}");
    assert!(!got.contains("test-only") && !got.contains("10.0.0.5"));
}

#[tokio::test]
async fn a_self_hosted_model_without_a_server_fails_the_turn() {
    let f = opencode("self-hosted/m", json!({ "driver": "opencode" }));
    let ended = turn(&f).await;
    let error = ended["errorMessage"].as_str().unwrap_or_default();
    assert!(error.contains("no self-hosted model server URL"), "{ended}");
}
