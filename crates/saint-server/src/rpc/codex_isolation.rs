//! A Codex home for one text generation: no tools, and a login the process cannot use up
//! (TypeScript `codexTextGenerationIsolation.ts`).
//!
//! The user's `config.toml` is never copied. Only the choice of model provider is carried over,
//! field by field. The refresh token stays behind: it works once, so a second process that
//! redeemed it would sign the user out.

use std::path::Path;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use toml_edit::{value, DocumentMut, Item, Table};

const SYSTEM_CONFIG: &[&str] = &[
    "/etc/codex/config.toml",
    "/etc/codex/managed_config.toml",
    "/etc/codex/requirements.toml",
];
/// Transport and credentials only. Commands that fetch a credential are refused.
const PROVIDER_KEYS: &[&str] = &[
    "name",
    "base_url",
    "env_key",
    "experimental_bearer_token",
    "wire_api",
    "query_params",
    "http_headers",
    "env_http_headers",
    "request_max_retries",
    "stream_max_retries",
    "stream_idle_timeout_ms",
    "requires_openai_auth",
    "supports_websockets",
];
const FEATURES_OFF: &[&str] = &[
    "shell_tool",
    "unified_exec",
    "apply_patch_freeform",
    "js_repl",
    "js_repl_tools_only",
    "code_mode",
    "multi_agent",
    "collab",
    "apps",
    "connectors",
    "plugins",
    "skill_mcp_dependency_install",
    "search_tool",
    "tool_search",
    "web_search",
    "web_search_request",
    "web_search_cached",
    "image_generation",
    "artifact",
    "memories",
    "memory_tool",
];
/// Codex refuses names it does not know on the command line but ignores them in the file. These
/// are the names that some versions since 0.177 lack.
const FEATURES_OFF_IN_FILE: &[&str] = &[
    "browser_use",
    "computer_use",
    "goals",
    "hooks",
    "in_app_browser",
    "sleep_tool",
    "tool_suggest",
    "view_image",
    "apps_mcp_gateway",
    "imagegen",
    "artifact_tool",
    "dynamic_tools",
];
const OPENAI_ENV: &[&str] = &[
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "OPENAI_BASE_URL",
    "OPENAI_ORGANIZATION",
    "OPENAI_ORG_ID",
    "OPENAI_PROJECT",
];
const AWS_ENV: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_ACCOUNT_ID",
    "AWS_BEARER_TOKEN_BEDROCK",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "AWS_CA_BUNDLE",
];
const PERSONAL_PLANS: &[&str] = &["free", "go", "plus", "pro", "prolite"];
const MINIMUM_VALIDITY_MS: i64 = 300_000;

/// Reads a variable the way the selected account sees it.
pub(super) type Lookup<'a> = &'a (dyn Fn(&str) -> Option<String> + Sync);

/// The user's routing, reduced to what a text-only process needs.
struct Routing {
    config: DocumentMut,
    credential_env: Vec<String>,
    aws: bool,
    aws_region: Option<String>,
    openai_login: bool,
}

/// Fills `isolated` and returns the variables that carry the credentials.
pub(super) fn prepare(
    home: &Path,
    isolated: &Path,
    model: &str,
    lookup: Lookup,
) -> Result<Vec<(String, String)>, String> {
    refuse_system_config()?;
    let source = match std::fs::read_to_string(home.join("config.toml")) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("Codex config.toml could not be read: {error}")),
    };
    let mut routing = routing(&source)?;
    let env = environment(&routing, lookup)?;
    let auth = home.join("auth.json");
    let auth = match std::fs::metadata(&auth) {
        Ok(found) if found.is_file() => {
            let auth = std::fs::read(&auth)
                .map_err(|error| format!("Codex auth.json could not be read: {error}"))?;
            Some(login(&auth, chrono::Utc::now().timestamp_millis())?)
        }
        Ok(_) => return Err("Codex auth.json must be a regular file.".to_string()),
        Err(_) => None,
    };
    let has_key =
        |(name, _): &(String, String)| name == "OPENAI_API_KEY" || name == "CODEX_API_KEY";
    if routing.openai_login && auth.is_none() && !env.iter().any(has_key) {
        return Err("Codex file-based login required for isolated text generation.".to_string());
    }
    let catalog = isolated.join("models.json");
    text_only(&mut routing.config, &catalog);
    write_private(&catalog, &model_catalog(model).to_string())?;
    write_private(&isolated.join("config.toml"), &routing.config.to_string())?;
    if let Some(auth) = auth {
        write_private(&isolated.join("auth.json"), &auth.to_string())?;
    }
    Ok(env)
}

/// Repeats the file's switches where no other configuration can override them.
pub(super) fn cli_args(isolated: &Path) -> Vec<String> {
    let catalog = json!(isolated.join("models.json").to_string_lossy());
    let mut switches = vec![
        r#"approval_policy="never""#.to_string(),
        r#"sandbox_mode="read-only""#.to_string(),
        r#"web_search="disabled""#.to_string(),
        "tools.web_search=false".to_string(),
        "experimental_use_unified_exec_tool=false".to_string(),
        format!("model_catalog_json={catalog}"),
        r#"model_reasoning_effort="low""#.to_string(),
    ];
    switches.extend(
        FEATURES_OFF
            .iter()
            .map(|name| format!("features.{name}=false")),
    );
    switches
        .into_iter()
        .flat_map(|switch| ["--config".to_string(), switch])
        .collect()
}

fn write_private(path: &Path, content: &str) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(path)
        .and_then(|mut file| file.write_all(content.as_bytes()))
        .map_err(|error| format!("The private Codex home could not be written: {error}"))
}

/// Machine-wide configuration applies to every Codex home and may add tools.
fn refuse_system_config() -> Result<(), String> {
    if let Some(path) = SYSTEM_CONFIG.iter().find(|path| Path::new(path).exists()) {
        return Err(format!(
            "Isolated Codex text generation is disabled because {path} can add or force tool \
             configuration outside Saint's isolated home."
        ));
    }
    #[cfg(target_os = "macos")]
    for key in ["config_toml_base64", "requirements_toml_base64"] {
        let read = std::process::Command::new("/usr/bin/defaults")
            .args(["read", "com.openai.codex", key])
            .output()
            .map_err(|error| format!("Managed Codex preferences could not be read: {error}"))?;
        let absent = !read.status.success()
            && String::from_utf8_lossy(&read.stderr).contains("does not exist");
        let empty = read.status.success() && read.stdout.trim_ascii().is_empty();
        if !absent && !empty {
            return Err(format!(
                "Isolated Codex text generation is disabled because managed macOS preference \
                 {key} can add or force tool configuration."
            ));
        }
    }
    Ok(())
}

fn text(table: &dyn toml_edit::TableLike, key: &str, at: &str) -> Result<Option<String>, String> {
    let Some(item) = table.get(key) else {
        return Ok(None);
    };
    match item.as_str() {
        Some(text) if !text.trim().is_empty() => Ok(Some(text.to_string())),
        _ => Err(format!("{at}.{key} must be a non-empty string.")),
    }
}

fn routing(source: &str) -> Result<Routing, String> {
    // The parser's own message quotes the line, which may hold a key.
    let root: DocumentMut = source
        .parse()
        .map_err(|_| "Codex config.toml is malformed.".to_string())?;
    let root = root.as_table();
    let mut config = DocumentMut::new();
    let profile_name = text(root, "profile", "config")?;
    let profile = match &profile_name {
        None => None,
        Some(name) => Some(
            root.get("profiles")
                .and_then(|profiles| profiles.get(name))
                .and_then(Item::as_table_like)
                .ok_or_else(|| format!("config.profile selects missing profile '{name}'."))?,
        ),
    };
    let chosen = |key: &str| -> Result<Option<String>, String> {
        if let (Some(profile), Some(name)) = (profile, &profile_name) {
            if let Some(found) = text(profile, key, &format!("profiles.{name}"))? {
                return Ok(Some(found));
            }
        }
        text(root, key, "config")
    };
    let id = chosen("model_provider")?.unwrap_or_else(|| "openai".to_string());
    config["model_provider"] = value(&id);
    config["cli_auth_credentials_store"] = value("file");
    if let Some(url) = chosen("chatgpt_base_url")? {
        config["chatgpt_base_url"] = value(url);
    }
    for key in ["openai_base_url", "forced_login_method"] {
        if let Some(found) = text(root, key, "config")? {
            config[key] = value(found);
        }
    }
    if let Some(workspace) = root.get("forced_chatgpt_workspace_id") {
        config["forced_chatgpt_workspace_id"] = workspace.clone();
    }

    let mut routing = Routing {
        config,
        credential_env: Vec::new(),
        aws: id == "amazon-bedrock",
        aws_region: None,
        openai_login: id == "openai",
    };
    let at = format!("model_providers.{id}");
    let source = match root.get("model_providers").and_then(|all| all.get(&id)) {
        Some(found) => found
            .as_table_like()
            .ok_or_else(|| format!("{at} must be a TOML table."))?,
        None if id == "openai" || routing.aws => return Ok(routing),
        None => {
            return Err(format!(
                "config.model_provider selects missing provider '{id}'."
            ))
        }
    };
    if routing.aws {
        routing.aws_region = bedrock_region(source)?;
        return Ok(routing);
    }
    if source.contains_key("auth") {
        return Err(format!(
            "{at}.auth is command-backed and cannot run during isolated text generation."
        ));
    }
    if source.contains_key("aws") {
        return Err(format!(
            "{at}.aws cannot be preserved safely for a custom provider. AWS routing is supported \
             only by the built-in amazon-bedrock provider."
        ));
    }
    let mut provider = Table::new();
    provider["name"] = value(&id);
    for key in PROVIDER_KEYS {
        if let Some(found) = source.get(key) {
            provider[*key] = found.clone();
        }
    }
    let mut names = Vec::new();
    names.extend(text(source, "env_key", &at)?);
    if let Some(headers) = source.get("env_http_headers") {
        let headers = headers
            .as_table_like()
            .ok_or_else(|| format!("{at}.env_http_headers must be a TOML table."))?;
        for (header, name) in headers.iter() {
            let name = name.as_str().ok_or_else(|| {
                format!("{at}.env_http_headers.{header} must name one environment variable.")
            })?;
            names.push(name.to_string());
        }
    }
    if let Some(name) = names.iter().find(|name| !is_credential_name(name)) {
        return Err(format!(
            "{at} names '{name}', which must be a provider credential environment variable, not a \
             process-control or application secret."
        ));
    }
    let asks_openai = source.get("requires_openai_auth").and_then(Item::as_bool);
    routing.openai_login = asks_openai == Some(true) && names.is_empty();
    routing.credential_env = names;
    let mut providers = Table::new();
    providers.set_implicit(true);
    providers.insert(&id, Item::Table(provider));
    routing.config["model_providers"] = Item::Table(providers);
    Ok(routing)
}

fn bedrock_region(source: &dyn toml_edit::TableLike) -> Result<Option<String>, String> {
    let at = "model_providers.amazon-bedrock";
    if let Some((key, _)) = source.iter().find(|(key, _)| *key != "aws") {
        return Err(format!(
            "{at}.{key} cannot override the built-in provider during isolated text generation."
        ));
    }
    let Some(aws) = source.get("aws") else {
        return Ok(None);
    };
    let aws = aws
        .as_table_like()
        .ok_or_else(|| format!("{at}.aws must be a TOML table."))?;
    if let Some((key, _)) = aws.iter().find(|(key, _)| *key != "region") {
        // A profile may run a `credential_process`.
        return Err(format!(
            "{at}.aws.{key} is not allowed during isolated text generation. Use direct AWS \
             environment credentials instead."
        ));
    }
    text(aws, "region", &format!("{at}.aws"))
}

/// A configuration file must not name a variable that steers the process or holds Saint's own
/// secrets, since its value is sent to the model provider.
fn is_credential_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let first = name.chars().next();
    let browser = ["BROWSER", "PLAYWRIGHT", "CHROME", "CDP"];
    let handle = ["TOKEN", "SOCK", "ENDPOINT", "WS"];
    let opens_browser = browser.iter().any(|word| {
        upper.find(word).is_some_and(|at| {
            let rest = &upper[at + word.len()..];
            handle.iter().any(|word| rest.contains(word))
        })
    });
    first.is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !matches!(
            upper.as_str(),
            "PATH"
                | "SYSTEMROOT"
                | "WINDIR"
                | "COMSPEC"
                | "PATHEXT"
                | "SSH_AUTH_SOCK"
                | "NODE_OPTIONS"
                | "BUN_OPTIONS"
                | "OPENSSL_CONF"
        )
        && !["LD_", "DYLD_", "SAINT_"]
            .iter()
            .any(|own| upper.starts_with(own))
        && !opens_browser
}

fn environment(routing: &Routing, lookup: Lookup) -> Result<Vec<(String, String)>, String> {
    let names = OPENAI_ENV.iter().copied();
    let mut names: Vec<&str> = names
        .chain(routing.credential_env.iter().map(String::as_str))
        .collect();
    if routing.aws {
        names.extend(AWS_ENV);
    }
    let mut env: Vec<(String, String)> = names
        .into_iter()
        .filter_map(|name| Some((name.to_string(), lookup(name)?)))
        .filter(|(_, value)| !value.trim().is_empty())
        .collect();
    if routing.aws {
        let has = |name: &str| env.iter().any(|(found, _)| found == name);
        let keys = has("AWS_ACCESS_KEY_ID") && has("AWS_SECRET_ACCESS_KEY");
        if !keys && !has("AWS_BEARER_TOKEN_BEDROCK") {
            return Err(
                "The selected AWS provider requires direct environment credentials; profile, \
                 process, container, and web-identity credential discovery are disabled."
                    .to_string(),
            );
        }
        env.push(("AWS_EC2_METADATA_DISABLED".into(), "true".into()));
        if let Some(region) = &routing.aws_region {
            env.retain(|(name, _)| name != "AWS_REGION");
            env.push(("AWS_REGION".into(), region.clone()));
        }
    }
    Ok(env)
}

fn text_only(config: &mut DocumentMut, catalog: &Path) {
    config["approval_policy"] = value("never");
    config["sandbox_mode"] = value("read-only");
    config["web_search"] = value("disabled");
    config["include_apply_patch_tool"] = value(false);
    config["experimental_use_freeform_apply_patch"] = value(false);
    config["experimental_use_unified_exec_tool"] = value(false);
    config["model_catalog_json"] = value(catalog.to_string_lossy().as_ref());
    let mut tools = Table::new();
    tools["web_search"] = value(false);
    tools["view_image"] = value(false);
    config["tools"] = Item::Table(tools);
    let mut features = Table::new();
    for name in FEATURES_OFF.iter().chain(FEATURES_OFF_IN_FILE) {
        features[*name] = value(false);
    }
    config["features"] = Item::Table(features);
}

/// Codex takes a model's tools from this list, so an unlisted one cannot bring its own.
fn model_catalog(model: &str) -> Value {
    json!({ "models": [{
        "slug": model,
        "display_name": model,
        "description": "Isolated Saint text generation without local or network tools.",
        "default_reasoning_level": "low",
        "supported_reasoning_levels": [{ "effort": "low", "description": "Low" }],
        "shell_type": "shell_command",
        "visibility": "hide",
        "minimal_client_version": "0.105.0",
        "supported_in_api": true,
        "priority": 0,
        "upgrade": null,
        "base_instructions": "Return the requested structured text. No local, network, \
            application, plugin, memory, image, artifact, or code-execution tools are available.",
        "supports_reasoning_summaries": false,
        "support_verbosity": false,
        "default_verbosity": null,
        "apply_patch_tool_type": null,
        "truncation_policy": { "mode": "bytes", "limit": 10_000 },
        "supports_parallel_tool_calls": false,
        "context_window": 272_000,
        "experimental_supported_tools": [],
        "input_modalities": ["text"],
        "prefer_websockets": false,
    }] })
}

fn claims(token: &str, label: &str) -> Result<Value, String> {
    let mut parts = token.split('.');
    let (Some(_), Some(body), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(format!(
            "Codex ChatGPT {label} is not a JWT and cannot be checked safely."
        ));
    };
    URL_SAFE_NO_PAD
        .decode(body.trim_end_matches('='))
        .ok()
        .and_then(|body| serde_json::from_slice::<Value>(&body).ok())
        .filter(Value::is_object)
        .ok_or_else(|| format!("Codex ChatGPT {label} is malformed and cannot be checked safely."))
}

/// The login without its refresh token.
fn login(source: &[u8], now_ms: i64) -> Result<Value, String> {
    let auth: Value = serde_json::from_slice(source)
        .ok()
        .filter(Value::is_object)
        .ok_or("Codex auth.json is malformed.")?;
    let first = |found: &[&Value]| -> Option<String> {
        let mut found = found.iter().filter_map(|value| value.as_str());
        let found = found.find(|text| !text.trim().is_empty())?;
        Some(found.trim().to_string())
    };
    let tokens = &auth["tokens"];
    let key = first(&[
        &auth["OPENAI_API_KEY"],
        &auth["openai_api_key"],
        &auth["apiKey"],
    ]);
    let mode = first(&[&auth["auth_mode"], &auth["authMode"]]).map(|mode| mode.to_lowercase());
    let by_key = match mode.as_deref() {
        Some("apikey" | "api-key") => true,
        Some("chatgpt" | "chatgptauthtokens") => false,
        None => key.is_some(),
        Some(_) => {
            return Err(
                "Codex auth.json uses an unrecognized credential format and cannot be \
                        shared with isolated text generation safely."
                    .to_string(),
            )
        }
    };
    if by_key {
        let key = key.ok_or(
            "Codex API-key auth is missing OPENAI_API_KEY and cannot be shared with isolated text \
             generation.",
        )?;
        return Ok(json!({ "auth_mode": "apikey", "OPENAI_API_KEY": key }));
    }
    let access = first(&[
        &tokens["access_token"],
        &tokens["accessToken"],
        &auth["access_token"],
        &auth["accessToken"],
    ])
    .ok_or(
        "Codex ChatGPT auth requires a refresh before isolated text generation, but refresh \
         tokens are never shared with the auxiliary process.",
    )?;
    let expiry = claims(&access, "access token")?["exp"]
        .as_f64()
        .ok_or("Codex ChatGPT access token is malformed and cannot be checked for expiry.")?;
    if expiry * 1000.0 <= (now_ms + MINIMUM_VALIDITY_MS) as f64 {
        return Err(
            "Codex ChatGPT access token expires before isolated text generation can \
                    safely finish; refresh the main Codex session first."
                .to_string(),
        );
    }
    let id = first(&[
        &tokens["id_token"],
        &tokens["idToken"],
        &auth["id_token"],
        &auth["idToken"],
    ])
    .ok_or(
        "Codex ChatGPT auth is missing an ID token, so workspace-managed cloud configuration \
         cannot be ruled out safely.",
    )?;
    let plan = claims(&id, "ID token")?["https://api.openai.com/auth"]["chatgpt_plan_type"]
        .as_str()
        .map(str::to_lowercase);
    if !plan.is_some_and(|plan| PERSONAL_PLANS.contains(&plan.as_str())) {
        return Err(
            "Codex ChatGPT workspace accounts are unavailable for isolated text \
                    generation because Codex can merge workspace-managed cloud configuration \
                    that re-enables tools."
                .to_string(),
        );
    }
    let mut kept = json!({ "access_token": access, "id_token": id, "refresh_token": "" });
    if let Some(account) = first(&[
        &tokens["account_id"],
        &tokens["accountId"],
        &auth["account_id"],
        &auth["accountId"],
    ]) {
        kept["account_id"] = json!(account);
    }
    let refreshed = chrono::DateTime::from_timestamp_millis(now_ms).unwrap_or_default();
    Ok(json!({
        "auth_mode": "chatgptAuthTokens",
        "tokens": kept,
        // Without a date Codex ignores the tokens.
        "last_refresh": refreshed.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(claims: Value) -> String {
        format!("h.{}.s", URL_SAFE_NO_PAD.encode(claims.to_string()))
    }

    fn chatgpt(exp: i64, plan: &str) -> Vec<u8> {
        let id = json!({ "https://api.openai.com/auth": { "chatgpt_plan_type": plan } });
        json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": null,
            "tokens": {
                "access_token": token(json!({ "exp": exp })),
                "id_token": token(id),
                "refresh_token": "once",
                "account_id": "acc",
            },
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn a_login_is_shared_without_its_refresh_token() {
        let shared = login(&chatgpt(1_000, "plus"), 0).unwrap();
        assert_eq!(shared["tokens"]["refresh_token"], "");
        assert_eq!(shared["tokens"]["account_id"], "acc");
        assert_eq!(shared["auth_mode"], "chatgptAuthTokens");
        assert!(!shared.to_string().contains("once"));
        assert!(login(&chatgpt(299, "plus"), 0)
            .unwrap_err()
            .contains("expires"));
        assert!(login(&chatgpt(1_000, "team"), 0)
            .unwrap_err()
            .contains("workspace"));
        let key = login(
            br#"{"OPENAI_API_KEY":"sk","tokens":{"refresh_token":"once"}}"#,
            0,
        );
        assert_eq!(
            key.unwrap(),
            json!({ "auth_mode": "apikey", "OPENAI_API_KEY": "sk" })
        );
    }

    #[test]
    fn only_the_provider_choice_is_carried_over() {
        let routing = routing(
            r#"
            profile = "work"
            notify = ["run-me"]
            [profiles.work]
            model_provider = "mine"
            [mcp_servers.tool]
            command = "run-me"
            [model_providers.mine]
            base_url = "http://localhost:1/v1"
            env_key = "MY_KEY"
            surprise = "run-me"
            "#,
        )
        .unwrap();
        let config = routing.config.to_string();
        assert!(
            config.contains("localhost:1") && !config.contains("run-me"),
            "{config}"
        );
        assert_eq!(routing.credential_env, ["MY_KEY"]);
        let env = environment(&routing, &|name| Some(format!("{name}!"))).unwrap();
        assert!(env.contains(&("MY_KEY".into(), "MY_KEY!".into())));
        assert!(!env.iter().any(|(name, _)| name.starts_with("AWS")));
    }

    #[test]
    fn unsafe_providers_are_refused() {
        let refused = |provider: &str| {
            routing(&format!(
                "model_provider = \"x\"\n[model_providers.x]\n{provider}"
            ))
            .err()
            .unwrap()
        };
        assert!(refused("auth = { command = \"a\" }").contains("command-backed"));
        for name in [
            "SAINT_AUTH_TOKEN",
            "ld_preload",
            "CHROME_CDP_ENDPOINT",
            "PATH",
            "A B",
        ] {
            assert!(refused(&format!("env_key = \"{name}\"")).contains(name));
        }
        assert!(routing("model_provider = \"gone\"").is_err());
        assert_eq!(
            routing("secret = sk-1 oops").err().unwrap(),
            "Codex config.toml is malformed."
        );
        let bedrock = "model_provider = \"amazon-bedrock\"\n[model_providers.amazon-bedrock.aws]\n";
        assert!(routing(&format!("{bedrock}profile = \"p\"")).is_err());
        let found = routing(&format!("{bedrock}region = \"eu\"")).unwrap();
        assert!(environment(&found, &|_| None).is_err());
    }
}
