//! A saved Claude login that can no longer renew itself. Only `claude auth login` helps then, so
//! the turn says that instead of reporting an interrupted task.

use serde_json::{json, Value};

use crate::config::ServerConfig;
use crate::provider_runtime::{
    has_usable_claude_cli_credentials, CLAUDE_DIRECT_CREDENTIAL_ENV_KEYS,
    CLAUDE_EXTERNAL_AUTH_ENV_KEYS,
};

/// `errorCode` of the turn; the web shows the sign-in row for it.
const ERROR_CODE: &str = "login_expired";
pub(crate) const MESSAGE: &str = "Claude login expired. Run `claude auth login`, then retry.";

/// The CLI reports a refused refresh token as a renewal still in progress, then exits before the
/// first request.
pub(crate) fn is_expired(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("sign-in token was still being refreshed")
        || text.contains("your claude session has expired")
}

/// The API refused the token during the turn.
pub(super) fn is_refused(assistant_error: Option<&str>, text: &str) -> bool {
    assistant_error == Some("authentication_failed") && text.contains("401")
}

/// Whether the account runs on the login that `claude auth login` saves, not on an API key, an
/// environment token or another service.
pub(super) fn uses_saved_login(config: &ServerConfig, settings: &Value, instance_id: &str) -> bool {
    let keys = || {
        CLAUDE_DIRECT_CREDENTIAL_ENV_KEYS
            .iter()
            .chain(CLAUDE_EXTERNAL_AUTH_ENV_KEYS)
    };
    let account = crate::provider_accounts::environment(config, settings, instance_id);
    if account
        .iter()
        .any(|(name, value)| keys().any(|key| key == name) && !value.trim().is_empty())
    {
        return false;
    }
    let own_folder = crate::provider_accounts::claude_config_dir(config, settings, instance_id);
    if own_folder.is_some() {
        // `apply_claude_process_env` hides what Saint was started with from such an account.
        return true;
    }
    let ambient = |keys: &[&str]| {
        keys.iter()
            .any(|key| std::env::var(key).is_ok_and(|value| !value.trim().is_empty()))
    };
    !ambient(CLAUDE_EXTERNAL_AUTH_ENV_KEYS)
        && (!ambient(CLAUDE_DIRECT_CREDENTIAL_ENV_KEYS)
            || has_usable_claude_cli_credentials(&config.home_dir, None))
}

/// `fields` of an activity payload with the code of this failure.
pub(super) fn with_error_code(fields: Option<Value>) -> Value {
    let mut fields = fields.filter(Value::is_object).unwrap_or_else(|| json!({}));
    fields["errorCode"] = json!(ERROR_CODE);
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_expired_login_is_recognized() {
        assert!(is_expired(
            "Claude Code couldn't start: its Sign-in token was still being refreshed, often by another process."
        ));
        assert!(is_expired(
            "Your Claude session has expired. Please log in."
        ));
        assert!(!is_expired("API Error: 529 overloaded"));
        assert!(is_refused(
            Some("authentication_failed"),
            "Failed to authenticate. API Error: 401"
        ));
        assert!(!is_refused(Some("authentication_failed"), "API Error: 403"));
        assert!(!is_refused(Some("rate_limit"), "API Error: 401"));
    }

    #[test]
    fn accounts_with_a_key_or_another_service_have_no_saved_login() {
        let (state, tmp) = crate::rpc::server_and_provider::tests::isolated_state();
        let own = tmp.join("own");
        let account = |environment: Value| {
            json!({ "providerInstances": { "claude_work": {
                "driver": "claudeAgent",
                "config": { "homePath": own },
                "environment": environment,
            } } })
        };
        let saved = |environment: Value| {
            uses_saved_login(&state.config, &account(environment), "claude_work")
        };
        assert!(saved(json!([])));
        for key in [
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
        ] {
            assert!(!saved(json!([{ "name": key, "value": "1" }])), "{key}");
        }
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn the_code_joins_the_usage_of_the_turn() {
        assert_eq!(
            with_error_code(None),
            json!({ "errorCode": "login_expired" })
        );
        assert_eq!(
            with_error_code(Some(json!({ "totalCostUsd": 1 }))),
            json!({ "totalCostUsd": 1, "errorCode": "login_expired" })
        );
    }
}
