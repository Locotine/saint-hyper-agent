//! How Antigravity is started and signed in (TypeScript `AntigravityAcpSupport.ts`).

use serde_json::{json, Value};

use super::text;

/// The environment the agent sees: the instance's own settings over Saint's.
pub(super) struct Env(pub Vec<(String, String)>);

impl Env {
    pub fn first(&self, keys: &[&str]) -> Option<String> {
        keys.iter().find_map(|key| {
            let own = self.0.iter().find(|(name, _)| name == key);
            let value = own
                .map(|(_, value)| value.clone())
                .or_else(|| std::env::var(key).ok())?;
            Some(value.trim().to_string()).filter(|value| !value.is_empty())
        })
    }
}

/// Nothing may open a browser, or replace the CLI, during a turn.
pub(crate) const OWN_ENV: [(&str, &str); 2] =
    [("NO_BROWSER", "true"), ("AGY_CLI_DISABLE_AUTO_UPDATE", "1")];

pub(super) fn capabilities(multi_folder: bool) -> Value {
    let mut out = json!({
        "fs": { "readTextFile": false, "writeTextFile": false },
        "terminal": false,
        "elicitation": { "form": {} },
    });
    if multi_folder {
        out["sessionCapabilities"] = json!({ "additionalDirectories": {} });
    }
    out
}

pub(super) fn wants_sign_in(code: i64, message: &str) -> bool {
    let pattern = r"(?i)\b(?:unauthenticated|not authenticated|authentication required|authorization required|auth(?:orization|entication) (?:required|failed|expired|error)|login required|missing (?:auth(?:orization|entication)?|credentials|token|api[- ]?key)|invalid (?:credentials|token|api[- ]?key)|access denied|permission denied|token expired)\b";
    code == -32000 && regex::Regex::new(pattern).is_ok_and(|found| found.is_match(message))
}

/// The `authenticate` request for what the agent offers, without anything interactive.
pub(super) fn sign_in(offered: &Value, env: &Env) -> Result<Value, String> {
    let methods: Vec<&str> = offered["authMethods"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|method| text(&method["id"]))
        .collect();
    let has = |id: &str| methods.contains(&id);
    let gemini = env.first(&["GEMINI_API_KEY", "GOOGLE_API_KEY"]);
    let google = env.first(&["GOOGLE_APPLICATION_CREDENTIALS"]);
    let method = if gemini.is_some() && has("gemini-api-key") {
        Some("gemini-api-key")
    } else if google.is_some() && has("agent-platform") {
        Some("agent-platform")
    } else {
        let login = ["oauth-personal", "oauth-business"];
        login
            .into_iter()
            .find(|id| has(id))
            .or(methods.first().copied())
    };
    method.map(|id| json!({ "methodId": id })).ok_or_else(|| {
        "Antigravity ACP authentication is unavailable. Run `agy` (or `agy acp --login`) to sign in, or set GEMINI_API_KEY.".into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        let pairs = pairs.iter();
        Env(pairs
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect())
    }

    #[test]
    fn a_key_goes_before_the_login() {
        let offer = |ids: &[&str]| json!({ "authMethods": ids.iter().map(|id| json!({ "id": id })).collect::<Vec<_>>() });
        let all = offer(&["oauth-personal", "gemini-api-key"]);
        let keyed = sign_in(&all, &env(&[("GEMINI_API_KEY", "k")])).unwrap();
        assert_eq!(keyed["methodId"], "gemini-api-key");
        let login = sign_in(&offer(&["other", "oauth-business"]), &env(&[]));
        assert_eq!(login.unwrap()["methodId"], "oauth-business");
        assert!(sign_in(&offer(&[]), &env(&[])).is_err());
        assert!(wants_sign_in(-32000, "Authentication required"));
        assert!(!wants_sign_in(-32000, "Boom"));
    }
}
