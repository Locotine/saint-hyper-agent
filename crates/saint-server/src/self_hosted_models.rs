//! A model server the user runs (vLLM, Ollama, llama.cpp, LM Studio, ...) that speaks the OpenAI
//! chat completions API, for example one serving Qwen. OpenCode carries the conversation: Saint
//! asks the server which models it has and hands OpenCode a provider for the selected one.

use std::time::Duration;

use serde_json::{json, Value};

/// OpenCode's id for the server; a model is selected as `self-hosted/<id the server lists>`.
const PROVIDER_ID: &str = "self-hosted";
const PROVIDER_NAME: &str = "Self-hosted";
const CONFIG_ENV: &str = "OPENCODE_CONFIG_CONTENT";
/// The config names this variable instead of holding the key.
const API_KEY_ENV: &str = "SAINT_SELF_HOSTED_API_KEY";
const LIST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelServer {
    url: String,
    api_key: Option<String>,
}

fn text<'a>(config: &'a Value, key: &str) -> Option<&'a str> {
    config[key]
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

impl ModelServer {
    /// The server an OpenCode account uses. The key always comes from where the address does, so
    /// one account's key never goes to another account's server.
    fn configured(settings: &Value, instance_id: &str) -> Option<Self> {
        let own = &settings["providerInstances"][instance_id]["config"];
        let shared = &settings["providers"]["opencode"];
        let inherits = instance_id == "opencode" || !own.is_object();
        let config = if text(own, "selfHostedUrl").is_none() && inherits {
            shared
        } else {
            own
        };
        Some(Self {
            url: text(config, "selfHostedUrl")?.to_string(),
            api_key: text(config, "selfHostedApiKey").map(str::to_string),
        })
    }

    /// The API root. A bare `http://host:8000` means its `/v1`, where these servers answer.
    fn api_root(&self) -> Result<reqwest::Url, String> {
        let mut url = reqwest::Url::parse(&self.url)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
            .ok_or("The self-hosted model server URL must start with http:// or https://.")?;
        let path = match url.path().trim_end_matches('/') {
            "" => "/v1".to_string(),
            path => path.to_string(),
        };
        url.set_path(&path);
        Ok(url)
    }

    /// The ids the server lists at `GET /models`.
    async fn list(&self) -> Result<Vec<String>, String> {
        let root = self.api_root()?;
        let mut url = root.clone();
        url.set_path(&format!("{}/models", root.path()));
        let failed = |reason: String| {
            let host = root.host_str().unwrap_or_default();
            let port = root
                .port()
                .map(|port| format!(":{port}"))
                .unwrap_or_default();
            format!("Self-hosted model server {host}{port} did not list its models: {reason}")
        };
        let client = reqwest::Client::builder()
            .timeout(LIST_TIMEOUT)
            .build()
            .map_err(|error| failed(error.to_string()))?;
        let mut request = client.get(url);
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.map_err(|error| {
            failed(match error {
                error if error.is_timeout() => "it did not answer in time.".to_string(),
                error if error.is_connect() => "it could not be reached.".to_string(),
                error => error.without_url().to_string(),
            })
        })?;
        if !response.status().is_success() {
            return Err(failed(format!("HTTP {}.", response.status().as_u16())));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|_| failed("the answer is not JSON.".to_string()))?;
        let Some(models) = body["data"].as_array() else {
            return Err(failed("the answer has no model list.".to_string()));
        };
        Ok(models
            .iter()
            .filter_map(|model| text(model, "id").map(str::to_string))
            .collect())
    }

    /// What OpenCode needs in its environment to run `model` on this server. Empty for a model
    /// of another provider, which then never sees the key.
    fn opencode_env(
        &self,
        model: Option<&str>,
        current_config: Option<&str>,
    ) -> Result<Vec<(&'static str, String)>, String> {
        let Some(id) = model.and_then(model_id) else {
            return Ok(Vec::new());
        };
        let mut config = match current_config.map(str::trim).filter(|v| !v.is_empty()) {
            None => json!({}),
            Some(raw) => serde_json::from_str::<Value>(raw)
                .ok()
                .filter(|config| {
                    let providers = &config["provider"];
                    config.is_object() && (providers.is_null() || providers.is_object())
                })
                .ok_or(format!("{CONFIG_ENV} is not a valid OpenCode config."))?,
        };
        let mut options = json!({ "baseURL": self.api_root()?.as_str() });
        let mut env = Vec::new();
        if let Some(key) = &self.api_key {
            options["apiKey"] = json!(format!("{{env:{API_KEY_ENV}}}"));
            env.push((API_KEY_ENV, key.clone()));
        }
        config["provider"][PROVIDER_ID] = json!({
            "npm": "@ai-sdk/openai-compatible",
            "name": PROVIDER_NAME,
            "options": options,
            "models": { id: { "name": id } },
        });
        env.push((CONFIG_ENV, config.to_string()));
        Ok(env)
    }
}

/// The server's own id of a selected model, when the model is on a self-hosted server.
fn model_id(model: &str) -> Option<&str> {
    let id = model.strip_prefix(PROVIDER_ID)?.strip_prefix('/')?;
    (!id.is_empty()).then_some(id)
}

/// The variables an OpenCode turn on `model` needs, empty unless a self-hosted server has it.
pub(crate) fn turn_env(
    settings: &Value,
    instance_id: &str,
    model: Option<&str>,
) -> Result<Vec<(&'static str, String)>, String> {
    if model.and_then(model_id).is_none() {
        return Ok(Vec::new());
    }
    let server = ModelServer::configured(settings, instance_id).ok_or(
        "This model is on a self-hosted server, but this OpenCode account has no self-hosted model server URL.",
    )?;
    let current_config =
        crate::provider_instances::environment_value(settings, instance_id, CONFIG_ENV)
            .or_else(|| std::env::var(CONFIG_ENV).ok());
    server.opencode_env(model, current_config.as_deref())
}

/// Adds the models of each OpenCode account's server to its status, or says why there are none.
/// Blocks for as long as the slowest server takes to answer.
pub(crate) fn add_to_statuses(settings: &Value, statuses: &mut Value) {
    let servers: Vec<(usize, ModelServer)> = statuses
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, status)| status["provider"] == "opencode" && status["available"] == true)
        .filter_map(|(index, status)| {
            let instance_id = status["instanceId"].as_str()?;
            Some((index, ModelServer::configured(settings, instance_id)?))
        })
        .collect();
    let listed: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = servers
            .iter()
            .map(|(index, server)| (*index, scope.spawn(|| list_blocking(server))))
            .collect();
        handles
            .into_iter()
            .map(|(index, handle)| {
                let listed = handle.join();
                (
                    index,
                    listed.unwrap_or_else(|e| std::panic::resume_unwind(e)),
                )
            })
            .collect()
    });
    for (index, listed) in listed {
        let status = &mut statuses[index];
        match listed {
            Err(message) => {
                status["status"] = json!("warning");
                status["message"] = json!(message);
            }
            Ok(ids) => {
                let Some(models) = status["models"].as_array_mut() else {
                    continue;
                };
                for id in ids {
                    let slug = format!("{PROVIDER_ID}/{id}");
                    // Also replaces the same model saved by hand as a custom one.
                    models.retain(|model| model["slug"] != slug.as_str());
                    models.push(json!({
                        "slug": slug,
                        "name": id,
                        "upstreamProviderId": PROVIDER_ID,
                        "upstreamProviderName": PROVIDER_NAME,
                    }));
                }
            }
        }
    }
}

/// Runs on a thread of its own, since the callers may or may not be inside the async runtime.
fn list_blocking(server: &ModelServer) -> Result<Vec<String>, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("Could not ask the self-hosted model server: {error}"))?
        .block_on(server.list())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// Answers one request with `body` and returns what was asked.
    fn serve(status: &str, body: Value) -> (String, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let body = body.to_string();
        let reply = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0, "the request ended early");
                request.extend_from_slice(&buffer[..read]);
            }
            stream.write_all(reply.as_bytes()).unwrap();
            String::from_utf8(request).unwrap().to_ascii_lowercase()
        });
        (url, served)
    }

    fn statuses() -> Value {
        json!([
            { "provider": "codex", "instanceId": "codex", "available": true, "models": [] },
            { "provider": "opencode", "instanceId": "opencode", "available": true,
              "status": "ready", "message": null,
              "models": [{ "slug": "default" }, { "slug": "self-hosted/Qwen/Qwen4-32B" }] },
        ])
    }

    #[test]
    fn a_servers_models_join_the_opencode_account() {
        let (url, served) = serve("200 OK", json!({ "data": [{ "id": "Qwen/Qwen4-32B" }] }));
        let settings = json!({ "providers": { "opencode": {
            "selfHostedUrl": url, "selfHostedApiKey": "test-only",
        } } });
        let mut listed = statuses();
        add_to_statuses(&settings, &mut listed);
        let request = served.join().unwrap();
        assert!(request.starts_with("get /v1/models "), "{request}");
        assert!(request.contains("authorization: bearer test-only"));
        assert_eq!(
            listed[1]["models"],
            json!([
                { "slug": "default" },
                { "slug": "self-hosted/Qwen/Qwen4-32B", "name": "Qwen/Qwen4-32B",
                  "upstreamProviderId": "self-hosted", "upstreamProviderName": "Self-hosted" },
            ])
        );
        assert_eq!(listed[1]["status"], "ready");
        assert_eq!(listed[0], statuses()[0]);
    }

    #[test]
    fn a_server_that_refuses_is_reported_without_the_key() {
        let (url, served) = serve("401 Unauthorized", json!({}));
        let settings = json!({ "providers": { "opencode": {
            "selfHostedUrl": format!("{url}/api/v3/"), "selfHostedApiKey": "test-only",
        } } });
        let mut listed = statuses();
        add_to_statuses(&settings, &mut listed);
        assert!(served.join().unwrap().starts_with("get /api/v3/models "));
        assert_eq!(listed[1]["status"], "warning");
        let message = listed[1]["message"].as_str().unwrap();
        assert!(message.ends_with("did not list its models: HTTP 401."));
        assert!(!message.contains("test-only"));
        assert_eq!(listed[1]["models"], statuses()[1]["models"]);
    }

    #[test]
    fn an_account_uses_its_own_server_and_key() {
        let settings = json!({
            "providers": { "opencode": { "selfHostedUrl": "http://shared", "selfHostedApiKey": "shared" } },
            "providerInstances": {
                "opencode_a": { "driver": "opencode", "config": { "selfHostedUrl": "http://a" } },
                "opencode_b": { "driver": "opencode", "config": {} },
                "opencode_c": { "driver": "opencode" },
            },
        });
        let configured = |id| ModelServer::configured(&settings, id);
        let own = configured("opencode_a").unwrap();
        assert_eq!((own.url.as_str(), own.api_key), ("http://a", None));
        assert_eq!(configured("opencode_b"), None);
        assert_eq!(configured("opencode_c"), configured("opencode"));
        assert_eq!(configured("opencode").unwrap().url, "http://shared");
    }

    #[test]
    fn opencode_gets_the_selected_model_and_keeps_the_users_config() {
        let server = ModelServer {
            url: "http://10.0.0.5:8000".into(),
            api_key: Some("test-only".into()),
        };
        let user = r#"{"theme":"x","provider":{"mine":{"name":"Mine"}}}"#;
        let env = server
            .opencode_env(Some("self-hosted/Qwen/Qwen4-32B"), Some(user))
            .unwrap();
        assert_eq!(env[0], (API_KEY_ENV, "test-only".to_string()));
        assert_eq!(env[1].0, CONFIG_ENV);
        assert!(!env[1].1.contains("test-only"));
        assert_eq!(
            serde_json::from_str::<Value>(&env[1].1).unwrap(),
            json!({ "theme": "x", "provider": {
                "mine": { "name": "Mine" },
                "self-hosted": {
                    "npm": "@ai-sdk/openai-compatible",
                    "name": "Self-hosted",
                    "options": {
                        "baseURL": "http://10.0.0.5:8000/v1",
                        "apiKey": "{env:SAINT_SELF_HOSTED_API_KEY}",
                    },
                    "models": { "Qwen/Qwen4-32B": { "name": "Qwen/Qwen4-32B" } },
                },
            } })
        );
        for other in [
            None,
            Some("default"),
            Some("anthropic/claude"),
            Some("self-hosted/"),
        ] {
            assert_eq!(server.opencode_env(other, None), Ok(Vec::new()));
        }
        assert!(server
            .opencode_env(Some("self-hosted/m"), Some("// not json"))
            .is_err());
        let bad = ModelServer {
            url: "file:///etc/passwd".into(),
            api_key: None,
        };
        assert!(bad.opencode_env(Some("self-hosted/m"), None).is_err());
    }
}
