//! What an OpenCode account offers: its models, agents and commands (TypeScript
//! `OpenCodeDiscovery.ts`). All three come from one short-lived server.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use serde_json::{json, Map, Value};
use tokio::sync::Mutex;

use super::{
    server::{NoServer, Server},
    text, Account, NAME,
};
use crate::AppState;

const KEEP_FOR: Duration = Duration::from_secs(10 * 60);

type Cache = HashMap<String, (Instant, Value)>;

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// `{ models, limits, cheapest, agents, commands }` of an account, and whether they were known already. One
/// server runs at a time, so callers that come together share its answer.
pub(crate) async fn offers(
    state: &Arc<AppState>,
    instance_id: &str,
    cwd: &Path,
    force: bool,
) -> Result<(Value, bool), String> {
    let settings = crate::rpc::server_and_provider::load_settings(state);
    let found = super::super::resolve_configured_binary(state, "opencode", instance_id);
    let (binary, _) = found.ok_or_else(|| format!("{NAME} CLI is not installed on this host."))?;
    let account = Account::of(&state.config, &settings, instance_id, binary);
    let key = json!([
        instance_id,
        account.binary,
        account.environment,
        account.external,
        account.experimental_web_sockets,
        cwd,
    ])
    .to_string();
    let mut cache = cache().lock().await;
    let known = cache.get(&key).filter(|(at, _)| at.elapsed() < KEEP_FOR);
    if let Some((_, known)) = known.filter(|_| !force) {
        return Ok((known.clone(), true));
    }
    let offered = ask(state, &account, cwd).await?;
    cache.retain(|_, (at, _)| at.elapsed() < KEEP_FOR);
    cache.insert(key, (Instant::now(), offered.clone()));
    Ok((offered, false))
}

async fn ask(state: &AppState, account: &Account, cwd: &Path) -> Result<Value, String> {
    let fallback = PathBuf::from("/");
    let cwd = if cwd.is_dir() { cwd } else { &fallback };
    let server = Server::open(state, account, &cwd.to_string_lossy(), true).await;
    let server = server.map_err(|error| match error {
        NoServer::Unavailable(message) | NoServer::Failed(message) => message,
    })?;
    let loaded = server.load().await;
    let (providers, agents, commands) =
        tokio::join!(server.providers(), server.agents(), server.commands());
    server.stop().await;
    let read = |answer: Result<Value, super::Refused>| answer.map_err(|refused| refused.message);
    loaded.map_err(|refused| refused.message)?;
    let providers = read(providers)?;
    let mut models = models(&providers);
    if account.external.is_none() {
        models.iter_mut().for_each(add_smaller_windows);
    }
    Ok(json!({
        "models": models,
        "limits": limits(&providers),
        "cheapest": cheapest(&providers),
        "agents": self::agents(&read(agents)?),
        "commands": self::commands(&read(commands)?),
    }))
}

fn sorted(mut rows: Vec<Value>, keys: &[&str]) -> Vec<Value> {
    rows.sort_by_cached_key(|row| {
        let key = |key: &&str| row[*key].as_str().unwrap_or_default().to_lowercase();
        keys.iter().map(key).collect::<Vec<_>>()
    });
    rows
}

/// The models of every provider the account can use.
fn models(configured: &Value) -> Vec<Value> {
    let providers = configured["providers"].as_array().into_iter().flatten();
    let models = providers.flat_map(|provider| {
        let models = provider["models"].as_object().into_iter().flatten();
        models.filter_map(|(id, model)| self::model(provider, id, model))
    });
    let keys = ["upstreamProviderName", "name", "slug"];
    sorted(models.collect(), &keys)
}

/// For each model with a price, the cheapest one of the same upstream provider. Models without a
/// price are left out: it is unknown, or they are free and may keep what they are sent.
fn cheapest(configured: &Value) -> Value {
    let mut found = Map::new();
    for provider in configured["providers"].as_array().into_iter().flatten() {
        let Some(provider_id) = text(&provider["id"]) else {
            continue;
        };
        let models = provider["models"].as_object().into_iter().flatten();
        let priced = models.filter_map(|(id, model)| {
            let price = |key: &str| model["cost"][key].as_f64().filter(|price| *price > 0.0);
            let price = (price("input")?, price("output")?);
            Some((format!("{provider_id}/{id}"), model, price))
        });
        let priced: Vec<_> = priced.collect();
        // A question is mostly input.
        let cheapest = priced
            .iter()
            .filter(|(_, model, _)| {
                model["status"] != "deprecated" && model["capabilities"]["output"]["text"] != false
            })
            .min_by(|(_, _, a), (_, _, b)| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        if let Some((cheapest, _, _)) = cheapest {
            found.extend(priced.iter().map(|(slug, _, _)| (slug.clone(), json!(cheapest))));
        }
    }
    Value::Object(found)
}

/// The token limits of each model, as OpenCode's config takes them.
fn limits(configured: &Value) -> Value {
    let mut found = Map::new();
    for provider in configured["providers"].as_array().into_iter().flatten() {
        let Some(provider_id) = text(&provider["id"]) else {
            continue;
        };
        for (id, model) in provider["models"].as_object().into_iter().flatten() {
            if model["limit"]["context"].as_u64().is_some_and(|limit| limit > 0) {
                found.insert(format!("{provider_id}/{id}"), model["limit"].clone());
            }
        }
    }
    Value::Object(found)
}

/// A server that Saint starts can run a model with less context than it has.
fn add_smaller_windows(row: &mut Value) {
    let window = row["defaultContextWindow"].as_str();
    if let Some(window) = window.and_then(saint_providers::context_window::tokens) {
        crate::rpc::server_and_provider::add_window_options(row, window, window);
    }
}

fn model(provider: &Value, id: &str, model: &Value) -> Option<Value> {
    let provider_id = text(&provider["id"])?;
    let mut row = json!({
        "slug": format!("{provider_id}/{id}"),
        "name": text(&model["name"]).unwrap_or(id),
        "upstreamProviderId": provider_id,
        "upstreamProviderName": text(&provider["name"]).unwrap_or(provider_id),
    });
    let efforts = efforts(model);
    if !efforts.is_empty() {
        let has = |wanted: &str| efforts.iter().any(|effort| effort["value"] == wanted);
        let options = &model["options"];
        let own = ["reasoningEffort", "reasoning_effort", "effort"]
            .iter()
            .find_map(|key| text(&options[*key]))
            .filter(|own| has(own));
        let default = own
            .map(str::to_string)
            .or_else(|| usual_effort(provider_id, &efforts));
        if let Some(default) = default {
            row["defaultReasoningEffort"] = json!(default);
        }
        row["supportedReasoningEfforts"] = json!(efforts);
    }
    let window = model["limit"]["context"].as_u64().filter(|limit| *limit > 0);
    if let Some(window) = window.map(saint_providers::context_window::id) {
        row["contextWindowOptions"] =
            json!([{ "value": window, "label": window.to_uppercase(), "isDefault": true }]);
        row["defaultContextWindow"] = json!(window);
    }
    Some(row)
}

/// The reasoning efforts among a model's variants. A server that lists variants has already
/// applied the user's changes, so none left means none.
fn efforts(model: &Value) -> Vec<Value> {
    let mut found: Vec<Value> = Vec::new();
    let mut add = |value: &str, of: &Value| {
        if found.iter().any(|known| known["value"] == value) {
            return;
        }
        let mut effort = json!({ "value": value });
        for key in ["label", "description"] {
            if let Some(said) = text(&of[key]) {
                effort[key] = json!(said);
            }
        }
        found.push(effort);
    };
    if let Some(variants) = model["variants"].as_object() {
        for (name, variant) in variants {
            if let Some(value) = variant.as_object().and_then(|v| variant_effort(name, v)) {
                add(value, variant);
            }
        }
        return found;
    }
    let options = [
        &model["reasoning_options"],
        &model["reasoningOptions"],
        &model["options"]["reasoning_options"],
        &model["options"]["reasoningOptions"],
    ];
    let options = options.into_iter().find_map(Value::as_array);
    for option in options.into_iter().flatten() {
        if option["type"] != "effort" {
            continue;
        }
        for value in option["values"].as_array().into_iter().flatten() {
            // OpenCode writes `none` as null.
            let value = if value.is_null() {
                Some("none")
            } else {
                text(value)
            };
            if let Some(value) = value {
                add(value, option);
            }
        }
    }
    found
}

fn variant_effort<'a>(name: &'a str, variant: &'a Map<String, Value>) -> Option<&'a str> {
    let direct = ["reasoningEffort", "reasoning_effort", "effort"];
    let nested = [
        ("thinkingConfig", "thinkingLevel"),
        ("thinkingConfig", "thinking_level"),
        ("thinking_config", "thinkingLevel"),
        ("thinking_config", "thinking_level"),
        ("reasoning", "effort"),
        ("reasoningConfig", "maxReasoningEffort"),
        ("reasoningConfig", "max_reasoning_effort"),
        ("reasoning_config", "maxReasoningEffort"),
        ("reasoning_config", "max_reasoning_effort"),
    ];
    let reasons = variant.is_empty()
        || variant.contains_key("thinking")
        || nested.iter().any(|(outer, _)| variant.contains_key(*outer));
    let direct = direct.iter().find_map(|key| text(variant.get(*key)?));
    let nested = || {
        let mut nested = nested.iter();
        nested.find_map(|(outer, inner)| text(&variant.get(*outer)?[*inner]))
    };
    let name = Some(name.trim()).filter(|name| reasons && !name.is_empty());
    direct.or_else(nested).or(name)
}

/// What a provider uses when nothing is chosen.
fn usual_effort(provider: &str, efforts: &[Value]) -> Option<String> {
    let provider = provider.to_lowercase();
    let usual: &[&str] = match provider.as_str() {
        _ if efforts.len() == 1 => return efforts[0]["value"].as_str().map(str::to_string),
        "openai" | "opencode" => &["medium", "high"],
        name if name == "anthropic" || name.starts_with("google") => &["high"],
        _ => &[],
    };
    let mut usual = usual.iter();
    let usual = usual.find(|usual| efforts.iter().any(|effort| effort["value"] == **usual));
    usual.map(|usual| usual.to_string())
}

/// The agents a turn can run as, not the ones it may delegate to.
fn agents(listed: &Value) -> Vec<Value> {
    let agents = listed.as_array().into_iter().flatten();
    let usable = agents.filter(|agent| {
        agent["hidden"] != true && matches!(agent["mode"].as_str(), Some("primary" | "all"))
    });
    let rows = usable.filter_map(|agent| {
        let name = text(&agent["name"])?;
        let words = name.split(['-', '_', '/']).filter(|word| !word.is_empty());
        let words = words.map(|word| {
            let mut chars = word.chars();
            let first = chars.next().into_iter().flat_map(char::to_uppercase);
            first.chain(chars).collect::<String>()
        });
        let title = words.collect::<Vec<_>>().join(" ");
        let mut row =
            json!({ "name": name, "displayName": text(&agent["displayName"]).unwrap_or(&title) });
        if let Some(description) = text(&agent["description"]) {
            row["description"] = json!(description);
        }
        let model = &agent["model"];
        if let (Some(provider), Some(model)) = (text(&model["providerID"]), text(&model["modelID"]))
        {
            row["model"] = json!(format!("{provider}/{model}"));
        }
        Some(row)
    });
    sorted(rows.collect(), &["displayName"])
}

fn commands(listed: &Value) -> Vec<Value> {
    let commands = listed.as_array().into_iter().flatten();
    let rows = commands.filter_map(|command| {
        let mut row = json!({ "name": text(&command["name"])? });
        if let Some(description) = text(&command["description"]) {
            row["description"] = json!(description);
        }
        Some(row)
    });
    sorted(rows.collect(), &["name"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cheapest_model_is_of_the_same_provider() {
        let priced = |input: f64, output: f64| json!({ "cost": { "input": input, "output": output } });
        let mut old = priced(0.1, 0.1);
        old["status"] = json!("deprecated");
        let found = cheapest(&json!({ "providers": [
            { "id": "a", "models": {
                "big": priced(5.0, 20.0), "small": priced(1.0, 4.0), "same": priced(1.0, 5.0),
                "free": priced(0.0, 0.0), "unknown": {}, "old": old,
            } },
            { "id": "b", "models": { "only": priced(0.5, 1.0) } },
        ] }));
        let expected = json!({
            "a/big": "a/small", "a/small": "a/small", "a/same": "a/small", "a/old": "a/small",
            "b/only": "b/only",
        });
        assert_eq!(found, expected);
    }

    #[test]
    fn models_say_what_can_be_chosen() {
        let listed = models(&json!({ "providers": [
            { "id": "openai", "name": "OpenAI", "models": {
                "gpt": { "name": "GPT", "limit": { "context": 400000 }, "variants": {
                    "low": { "reasoningEffort": "low" }, "medium": { "reasoningEffort": "medium" },
                    "fast": { "serviceTier": "priority" },
                } },
                "plain": { "variants": {}, "reasoning_options": [{ "type": "effort", "values": ["high"] }] },
            } },
            { "id": "anthropic", "name": "Anthropic", "options": { "apiKey": "secret" }, "models": {
                "opus": { "name": "Opus", "limit": { "context": 1000000 },
                    "variants": { "high": { "thinking": { "budgetTokens": 1 } }, "max": {} } },
                "old": { "name": "Old", "reasoning_options": [{ "type": "effort", "values": [null, "high"] }] },
            } },
        ] }));
        let slugs: Vec<_> = listed.iter().map(|m| m["slug"].as_str().unwrap()).collect();
        let sorted = [
            "anthropic/old",
            "anthropic/opus",
            "openai/gpt",
            "openai/plain",
        ];
        assert_eq!(slugs, sorted);
        assert_eq!(listed[0]["supportedReasoningEfforts"][0]["value"], "none");
        assert_eq!(listed[1]["defaultReasoningEffort"], "high");
        assert_eq!(listed[1]["defaultContextWindow"], "1m");
        let efforts = json!([{ "value": "low" }, { "value": "medium" }]);
        assert_eq!(listed[2]["supportedReasoningEfforts"], efforts);
        assert_eq!(listed[2]["defaultReasoningEffort"], "medium");
        assert_eq!(listed[2]["contextWindowOptions"][0]["label"], "400K");
        assert_eq!(listed[3]["name"], "plain");
        assert!(listed[3].get("supportedReasoningEfforts").is_none());
        assert!(!json!(listed).to_string().contains("secret"));
    }

    #[test]
    fn only_agents_a_turn_can_run_as_are_listed() {
        let listed = agents(&json!([
            { "name": "plan", "mode": "primary" },
            { "name": "general", "mode": "subagent" },
            { "name": "code-review", "mode": "all", "model": { "providerID": "p", "modelID": "m" } },
            { "name": "title", "mode": "primary", "hidden": true },
        ]));
        assert_eq!(
            json!(listed),
            json!([
                { "name": "code-review", "displayName": "Code Review", "model": "p/m" },
                { "name": "plan", "displayName": "Plan" },
            ])
        );
    }
}
