//! Resolves an exact provider/model target against live provider state (TypeScript
//! `targetResolver.ts` and `loadProviderAvailabilities` of `AgentGateway.ts`): the instance
//! must exist and be enabled, the provider must be available, the model must be one its live
//! catalog lists, and every option must be one the model advertises. Also builds the target
//! construction guidance `saint_capabilities` returns.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use super::model_capabilities::{
    context_window_suffix, contract_efforts, get_model_capabilities, primary_effort_option_key,
    strip_context_window_suffix, supports_auto_effort_routing, validate_model_selection_effort, AUTO_EFFORT_ROUTING_LEVELS, AUTO_EFFORT_VALUE,
};
use super::GatewayError;
use crate::provider_instances::{derive_provider_instances, PROVIDER_KINDS};
use crate::rpc::server_and_provider::{load_settings, provider_statuses_blocking};
use crate::rpc_ws::RpcOutcome;
use crate::AppState;

/// TypeScript `providerDefaultModel`.
fn provider_default_model(provider: &str) -> Option<&'static str> {
    crate::rpc::features::flow_fallback_model(provider)
}

/// TypeScript `AgentGatewayProviderInstanceAvailability`.
#[derive(Debug, Clone)]
pub(super) struct InstanceAvailability {
    pub instance_id: String,
    pub display_name: String,
    pub is_default: bool,
    pub enabled: bool,
    pub available: Option<bool>,
    pub auth_status: Option<String>,
}

/// TypeScript `AgentGatewayProviderAvailability`.
#[derive(Debug, Clone)]
pub(super) struct ProviderAvailability {
    pub enabled: bool,
    pub available: Option<bool>,
    pub auth_status: Option<String>,
    pub message: Option<String>,
    pub instances: Vec<InstanceAvailability>,
}

impl InstanceAvailability {
    fn to_json(&self) -> Value {
        let mut out = json!({
            "instanceId": self.instance_id,
            "displayName": self.display_name,
            "isDefault": self.is_default,
            "enabled": self.enabled,
        });
        add_status(&mut out, self.available, self.auth_status.as_deref());
        out
    }
}

impl ProviderAvailability {
    pub(super) fn to_json(&self, provider: &str) -> Value {
        let mut out = json!({
            "provider": provider,
            "enabled": self.enabled,
            "instances": self.instances.iter().map(InstanceAvailability::to_json).collect::<Vec<_>>(),
        });
        add_status(&mut out, self.available, self.auth_status.as_deref());
        if let Some(message) = &self.message {
            out["message"] = json!(message);
        }
        out
    }
}

fn add_status(out: &mut Value, available: Option<bool>, auth_status: Option<&str>) {
    if let Some(available) = available {
        out["available"] = json!(available);
    }
    if let Some(auth_status) = auth_status {
        out["authStatus"] = json!(auth_status);
    }
}

/// The catalogs of every provider, in [`PROVIDER_KINDS`] order.
pub(super) async fn load_provider_catalogs(
    state: &Arc<AppState>,
    cwd: Option<&str>,
) -> Vec<ProviderCatalog> {
    let availabilities = load_provider_availabilities(state).await;
    futures_util::future::join_all(PROVIDER_KINDS.iter().map(|provider| {
        load_provider_catalog(state, provider, availabilities.get(provider), None, cwd)
    }))
    .await
}

/// TypeScript `loadProviderAvailabilities`.
pub(super) async fn load_provider_availabilities(
    state: &AppState,
) -> HashMap<&'static str, ProviderAvailability> {
    let settings = load_settings(state);
    let statuses = provider_statuses_blocking(state).await;
    let status_of = |driver: &str, instance: &str| -> Option<Value> {
        statuses.as_array()?.iter().rev().find_map(|row| {
            let row_driver = row["driver"].as_str().or(row["provider"].as_str())?;
            let row_instance = row["instanceId"].as_str().or(row["provider"].as_str())?;
            (row_driver == driver && row_instance == instance).then(|| row.clone())
        })
    };
    let instances = derive_provider_instances(&settings);
    PROVIDER_KINDS
        .iter()
        .map(|provider| {
            let status = status_of(provider, provider);
            let provider_instances = instances
                .iter()
                .filter(|i| i.driver == *provider)
                .map(|i| {
                    let status = status_of(&i.driver, &i.instance_id);
                    InstanceAvailability {
                        instance_id: i.instance_id.clone(),
                        display_name: i.display_name.clone(),
                        is_default: i.is_default,
                        enabled: i.enabled,
                        available: status.as_ref().and_then(|s| s["available"].as_bool()),
                        auth_status: status
                            .as_ref()
                            .and_then(|s| s["authStatus"].as_str().map(ToString::to_string)),
                    }
                })
                .collect();
            let availability = ProviderAvailability {
                enabled: settings["providers"][*provider]["enabled"] != false,
                available: status.as_ref().and_then(|s| s["available"].as_bool()),
                auth_status: status
                    .as_ref()
                    .and_then(|s| s["authStatus"].as_str().map(ToString::to_string)),
                message: status
                    .as_ref()
                    .and_then(|s| s["message"].as_str())
                    .filter(|m| !m.is_empty())
                    .map(ToString::to_string),
                instances: provider_instances,
            };
            (*provider, availability)
        })
        .collect()
}

/// TypeScript `AgentGatewayProviderCatalog`.
#[derive(Debug, Clone)]
pub(super) struct ProviderCatalog {
    pub provider: String,
    pub default_model: Option<&'static str>,
    pub models: Vec<Value>,
    pub instances: Vec<Value>,
    pub enabled: bool,
    pub available: bool,
    pub auth_status: Option<String>,
    pub source: Option<String>,
    pub error: Option<String>,
}

impl ProviderCatalog {
    pub(super) fn to_json(&self) -> Value {
        let mut out = json!({
            "provider": self.provider,
            "defaultModel": self.default_model,
            "models": self.models,
            "instances": self.instances,
            "enabled": self.enabled,
            "available": self.available,
        });
        if let Some(auth) = &self.auth_status {
            out["authStatus"] = json!(auth);
        }
        if let Some(source) = &self.source {
            out["source"] = json!(source);
        }
        if let Some(error) = &self.error {
            out["error"] = json!(error);
        }
        out
    }
}

async fn list_models(
    state: &Arc<AppState>,
    provider: &str,
    instance_id: Option<&str>,
    cwd: Option<&str>,
) -> Result<(Vec<Value>, Option<String>), String> {
    let mut payload = json!({ "provider": provider });
    if let Some(instance) = instance_id {
        payload["instanceId"] = json!(instance);
    }
    if let Some(cwd) = cwd {
        payload["cwd"] = json!(cwd);
    }
    let (tx, _rx) = mpsc::channel(1);
    match crate::rpc::server_and_provider::handle(
        state.clone(),
        "provider.listModels",
        payload,
        "agent-gateway-target".into(),
        tx,
    )
    .await
    {
        RpcOutcome::Unary(Ok(result)) => Ok((
            result["models"].as_array().cloned().unwrap_or_default(),
            result["source"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
        )),
        RpcOutcome::Unary(Err(error)) => Err(error.message),
        _ => Err("provider.listModels did not answer.".to_string()),
    }
}

/// TypeScript `loadAgentGatewayProviderCatalog`.
pub(super) async fn load_provider_catalog(
    state: &Arc<AppState>,
    provider: &str,
    availability: Option<&ProviderAvailability>,
    instance_id: Option<&str>,
    cwd: Option<&str>,
) -> ProviderCatalog {
    let default_model = provider_default_model(provider);
    let instances = availability
        .map(|a| {
            a.instances
                .iter()
                .map(|i| {
                    json!({
                        "instanceId": i.instance_id,
                        "displayName": i.display_name,
                        "isDefault": i.is_default,
                        "enabled": i.enabled,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let enabled = availability.map_or(true, |a| a.enabled);
    let auth_status = availability.and_then(|a| a.auth_status.clone());
    let message = availability.and_then(|a| a.message.clone());
    let unavailable = if !enabled {
        Some(format!(
            "Provider \"{provider}\" is disabled in Saint settings."
        ))
    } else if availability.and_then(|a| a.available) == Some(false) {
        Some(message.unwrap_or_else(|| format!("Provider \"{provider}\" is not available.")))
    } else if auth_status.as_deref() == Some("unauthenticated") {
        Some(message.unwrap_or_else(|| format!("Provider \"{provider}\" is not authenticated.")))
    } else {
        None
    };
    let mut catalog = ProviderCatalog {
        provider: provider.to_string(),
        default_model,
        models: Vec::new(),
        instances,
        enabled,
        available: false,
        auth_status,
        source: None,
        error: None,
    };
    if let Some(reason) = unavailable {
        catalog.error = Some(reason);
        return catalog;
    }
    match list_models(state, provider, instance_id, cwd).await {
        Ok((models, source)) => {
            catalog.available = !models.is_empty() || default_model.is_some();
            catalog.models = models;
            catalog.source = source;
        }
        Err(error) => {
            catalog.available = default_model.is_some();
            catalog.error = Some(error);
        }
    }
    catalog
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Advertised {
    Yes,
    No,
    WhenDiscovered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Validation {
    Effort,
    FastMode,
    ThinkingToggle,
    ContextWindow,
    NonEmptyString,
}

/// TypeScript `ProviderTargetOptionRuleSpec`.
#[derive(Debug, Clone)]
struct OptionSpec {
    key: &'static str,
    value_type: &'static str,
    allowed: Vec<Value>,
    discovered: bool,
    advertised: Advertised,
    validation: Validation,
    allows_custom: bool,
}

fn spec(
    key: &'static str,
    value_type: &'static str,
    allowed: Vec<Value>,
    discovered: bool,
    advertised: Advertised,
    validation: Validation,
    allows_custom: bool,
) -> OptionSpec {
    OptionSpec {
        key,
        value_type,
        allowed,
        discovered,
        advertised,
        validation,
        allows_custom,
    }
}

/// TypeScript `PROVIDER_TARGET_OPTION_RULES`: the primary option key and the option rules.
fn provider_option_config(provider: &str) -> (&'static str, Vec<OptionSpec>) {
    use Advertised::{No, WhenDiscovered, Yes};
    use Validation::*;
    let effort = |key| {
        spec(
            key,
            "string",
            contract_efforts(provider),
            false,
            Yes,
            Effort,
            false,
        )
    };
    let discovered_effort = |key| spec(key, "string", vec![], true, Yes, Effort, false);
    let boolean = |key, v| spec(key, "boolean", vec![], true, No, v, false);
    let window = |key, adv| spec(key, "string", vec![], true, adv, ContextWindow, false);
    let custom = |key| spec(key, "string", vec![], true, Yes, NonEmptyString, true);
    match provider {
        "codex" => (
            "reasoningEffort",
            vec![
                effort("reasoningEffort"),
                boolean("fastMode", FastMode),
                window("contextWindow", WhenDiscovered),
            ],
        ),
        "claudeAgent" => (
            "effort",
            vec![
                effort("effort"),
                boolean("fastMode", FastMode),
                boolean("thinking", ThinkingToggle),
                window("autoCompactWindow", WhenDiscovered),
                window("contextWindow", No),
            ],
        ),
        "antigravity" => (
            "reasoningEffort",
            vec![
                discovered_effort("reasoningEffort"),
                boolean("fastMode", FastMode),
            ],
        ),
        "opencode" => (
            "variant",
            vec![
                discovered_effort("variant"),
                custom("agent"),
                window("contextWindow", WhenDiscovered),
            ],
        ),
        _ => ("reasoningEffort", Vec::new()),
    }
}

fn option_spec(provider: &str, option_id: &str) -> Option<OptionSpec> {
    provider_option_config(provider)
        .1
        .into_iter()
        .find(|s| s.key == option_id)
}

/// TypeScript `AgentGatewayTargetOptionRule`.
#[derive(Debug, Clone)]
struct OptionRule {
    key: String,
    value_type: &'static str,
    allowed: Vec<Value>,
    discovered: bool,
    allows_custom: Option<bool>,
}

impl OptionRule {
    fn to_json(&self) -> Value {
        let mut out = json!({
            "key": self.key,
            "valueType": self.value_type,
            "allowedValues": self.allowed,
            "allowedValuesSource": if self.discovered { "model-discovery" } else { "provider-contract" },
        });
        if let Some(custom) = self.allows_custom {
            out["allowsCustomValue"] = json!(custom);
        }
        out
    }
}

/// TypeScript `providerTargetOptionRules`.
fn provider_option_rules(provider: &str) -> Vec<OptionRule> {
    provider_option_config(provider)
        .1
        .into_iter()
        .filter(|s| s.advertised == Advertised::Yes)
        .map(|s| OptionRule {
            key: s.key.to_string(),
            value_type: s.value_type,
            allowed: s.allowed,
            discovered: s.discovered,
            allows_custom: s.allows_custom.then_some(true),
        })
        .collect()
}

/// TypeScript `convertDiscoveredOptionValue`.
fn convert_discovered_value(value: &str, value_type: &str) -> Option<Value> {
    match value_type {
        "string" => Some(json!(value)),
        "number" => value
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(|n| json!(n)),
        _ => match value {
            "true" => Some(json!(true)),
            "false" => Some(json!(false)),
            _ => None,
        },
    }
}

fn str_list(list: &Value, key: &str) -> Vec<String> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry[key].as_str().map(ToString::to_string))
        .collect()
}

/// TypeScript `modelTargetOptionRules`.
fn model_option_rules(provider: &str, model: &Value) -> Vec<OptionRule> {
    let mut rules = provider_option_rules(provider);
    fn replace(rules: &mut [OptionRule], key: &str, values: Vec<Value>, allow_empty: bool) {
        if values.is_empty() && !allow_empty {
            return;
        }
        if let Some(rule) = rules.iter_mut().find(|r| r.key == key) {
            rule.allowed = values;
            rule.discovered = true;
            if rule.allows_custom == Some(true) {
                rule.allows_custom = Some(false);
            }
        }
    }
    let efforts: Vec<Value> = str_list(&model["supportedReasoningEfforts"], "value")
        .into_iter()
        .map(Value::from)
        .collect();
    let primary = provider_option_config(provider).0;
    if rules
        .iter()
        .find(|r| r.key == primary)
        .map(|r| r.allows_custom)
        != Some(Some(true))
    {
        replace(&mut rules, primary, efforts, false);
    }
    for descriptor in model["optionDescriptors"].as_array().into_iter().flatten() {
        let id = descriptor["id"].as_str().unwrap_or_default();
        if let Some(spec) = option_spec(provider, id) {
            if spec.advertised == Advertised::WhenDiscovered {
                rules.push(OptionRule {
                    key: spec.key.to_string(),
                    value_type: spec.value_type,
                    allowed: Vec::new(),
                    discovered: true,
                    allows_custom: None,
                });
            }
        }
        let Some(value_type) = rules.iter().find(|r| r.key == id).map(|r| r.value_type) else {
            continue;
        };
        if descriptor["type"] == "select" {
            let values = str_list(&descriptor["options"], "id")
                .iter()
                .filter_map(|v| convert_discovered_value(v, value_type))
                .collect();
            replace(&mut rules, id, values, true);
        } else if descriptor["type"] == "boolean" {
            replace(&mut rules, id, vec![json!(true), json!(false)], false);
        }
    }
    rules
}

/// TypeScript `preferredExampleOptionValue`.
fn preferred_example_value(rule: &OptionRule) -> Option<Value> {
    let preferences: &[&str] = match rule.key.as_str() {
        "reasoningEffort" => &["medium", "low"],
        "thinkingLevel" => &["LOW", "low"],
        _ => &["low"],
    };
    preferences
        .iter()
        .map(|p| json!(p))
        .find(|p| rule.allowed.contains(p))
        .or_else(|| rule.allowed.first().cloned())
}

/// TypeScript `exampleOptionsForRules`.
fn example_options(primary: &str, rules: &[OptionRule]) -> Value {
    let rule = rules
        .iter()
        .find(|r| r.key == primary && !r.allowed.is_empty())
        .or_else(|| rules.iter().find(|r| !r.allowed.is_empty()));
    let mut out = Map::new();
    if let Some(rule) = rule {
        if let Some(value) = preferred_example_value(rule) {
            out.insert(rule.key.clone(), value);
        }
    }
    Value::Object(out)
}

/// TypeScript `agentGatewayTargetOptionGuidance`, with `modelValueSource` first.
pub(super) fn target_option_guidance(catalog: &ProviderCatalog) -> Value {
    let provider = catalog.provider.as_str();
    let primary = provider_option_config(provider).0;
    let provider_rules = provider_option_rules(provider);
    let mut by_model = Map::new();
    let mut rules_by_slug: HashMap<String, Vec<OptionRule>> = HashMap::new();
    for model in &catalog.models {
        let slug = model["slug"].as_str().unwrap_or_default().to_string();
        let rules = model_option_rules(provider, model);
        by_model.insert(
            slug.clone(),
            Value::Array(rules.iter().map(OptionRule::to_json).collect()),
        );
        rules_by_slug.insert(slug, rules);
    }
    let example_model = catalog
        .models
        .first()
        .and_then(|m| m["slug"].as_str().map(ToString::to_string))
        .or_else(|| catalog.default_model.map(ToString::to_string));
    let example_rules = example_model
        .as_ref()
        .and_then(|m| rules_by_slug.get(m))
        .unwrap_or(&provider_rules);
    let example_target = match (&example_model, catalog.available) {
        (Some(model), true) => json!({
            "provider": provider,
            "instanceId": provider,
            "model": model,
            "options": example_options(primary, example_rules),
        }),
        _ => Value::Null,
    };
    json!({
        "modelValueSource": "providers[].models[].slug",
        "primaryOptionKey": primary,
        "alternativeOptionKeys": provider_rules
            .iter()
            .map(|r| r.key.clone())
            .filter(|k| k != primary)
            .collect::<Vec<_>>(),
        "optionSelectionRule": "Use optionsByModel[model] when present. Its keys and valueType are authoritative. Choose from allowedValues unless allowsCustomValue is true; otherwise use providerOptions.",
        "providerOptions": provider_rules.iter().map(OptionRule::to_json).collect::<Vec<_>>(),
        "optionsByModel": by_model,
        "exampleTarget": example_target,
    })
}

/// Models listed per provider in the summary; a provider asked for by name lists all of them.
const SUMMARY_MODELS_MAX: usize = 60;

/// One provider in the `saint_capabilities` summary: what choosing a target takes, which is the
/// model slugs with the values of each option. `options` holds the same rules as
/// [`target_option_guidance`], without the display data of the full catalog.
pub(super) fn target_summary(catalog: &ProviderCatalog) -> Value {
    let provider = catalog.provider.as_str();
    let models: Vec<Value> = catalog
        .models
        .iter()
        .take(SUMMARY_MODELS_MAX)
        .map(|model| {
            let options: Map<String, Value> = model_option_rules(provider, model)
                .into_iter()
                .filter(|rule| !rule.allowed.is_empty())
                .map(|rule| (rule.key, Value::Array(rule.allowed)))
                .collect();
            json!({ "slug": model["slug"], "options": options })
        })
        .collect();
    let mut out = json!({
        "provider": provider,
        "available": catalog.available,
        "defaultModel": catalog.default_model,
        "instances": catalog.instances,
        "models": models,
    });
    if !catalog.enabled {
        out["enabled"] = json!(false);
    }
    if let Some(error) = &catalog.error {
        out["error"] = json!(error);
    }
    if catalog.models.len() > SUMMARY_MODELS_MAX {
        out["moreModels"] = json!(catalog.models.len() - SUMMARY_MODELS_MAX);
    }
    let custom: Vec<String> = provider_option_rules(provider)
        .into_iter()
        .filter(|rule| rule.allows_custom == Some(true))
        .map(|rule| rule.key)
        .collect();
    if !custom.is_empty() {
        out["customOptions"] = json!(custom);
    }
    out
}

/// TypeScript `failUnavailableOption`.
fn unavailable_option(target: &Value, option: &str, available: &[String]) -> GatewayError {
    let provider = target["provider"].as_str().unwrap_or_default();
    let model = target["model"].as_str().unwrap_or_default();
    let listed = if available.is_empty() {
        String::new()
    } else {
        format!(" Available values: {}.", available.join(", "))
    };
    GatewayError::new(
        "model_option_unavailable",
        format!("Option \"{option}\" is not available for {provider}/{model}.{listed}"),
        Some(json!({
            "provider": provider,
            "model": model,
            "option": option,
            "available": available,
        })),
    )
}

/// TypeScript `normalizedEffortValue`.
fn effort_text(value: &Value) -> Option<String> {
    match value {
        Value::Number(n) => n.as_f64().map(super::inline_visual_spec::js_number),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// JavaScript `String(value)` for option values.
fn js_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n
            .as_f64()
            .map(super::inline_visual_spec::js_number)
            .unwrap_or_default(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".to_string(),
        Value::Array(_) => String::new(),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

fn auto_capable(provider: &str) -> bool {
    matches!(provider, "codex" | "claudeAgent" | "antigravity")
}

fn allowed_text(spec: &OptionSpec) -> Vec<String> {
    spec.allowed.iter().map(js_string).collect()
}

/// TypeScript `validateOptionsWithoutCatalog`.
fn validate_options_without_catalog(target: &Value) -> Result<(), GatewayError> {
    let provider = target["provider"].as_str().unwrap_or_default();
    for (option_id, value) in target["options"].as_object().into_iter().flatten() {
        let Some(spec) = option_spec(provider, option_id) else {
            return Err(unavailable_option(target, option_id, &[]));
        };
        match spec.validation {
            Validation::Effort => {
                let effort = effort_text(value);
                let available = allowed_text(&spec);
                let auto_allowed =
                    effort.as_deref() == Some(AUTO_EFFORT_VALUE) && auto_capable(provider);
                match effort {
                    Some(e) if auto_allowed || available.contains(&e) => {}
                    Some(e) => return Err(unavailable_option(target, &e, &available)),
                    None => return Err(unavailable_option(target, option_id, &available)),
                }
            }
            Validation::FastMode | Validation::ThinkingToggle => {
                if value != &Value::Bool(false) {
                    return Err(unavailable_option(target, option_id, &[]));
                }
            }
            Validation::ContextWindow => return Err(unavailable_option(target, option_id, &[])),
            Validation::NonEmptyString => {
                if value.as_str().map_or(true, |s| s.trim().is_empty()) {
                    return Err(unavailable_option(target, option_id, &[]));
                }
            }
        }
    }
    Ok(())
}

/// TypeScript `validateDiscoveredDescriptorOption`.
fn validate_discovered_option(
    target: &Value,
    descriptor: &Value,
    option_id: &str,
    value: &Value,
) -> Result<(), GatewayError> {
    let advertised = descriptor["optionDescriptors"]
        .as_array()
        .and_then(|list| list.iter().find(|o| o["id"] == option_id));
    if let Some(advertised) = advertised {
        if advertised["type"] == "select" {
            let available = str_list(&advertised["options"], "id");
            let text = js_string(value);
            if available.contains(&text) {
                return Ok(());
            }
            return Err(unavailable_option(target, &text, &available));
        }
        if advertised["type"] == "boolean" && value.is_boolean() {
            return Ok(());
        }
    }
    Err(unavailable_option(target, option_id, &[]))
}

/// TypeScript `DISCOVERED_EFFORT_OPTION_IDS`.
const DISCOVERED_EFFORT_OPTION_IDS: [&str; 5] = [
    "reasoningEffort",
    "effort",
    "thinkingLevel",
    "thinkingBudget",
    "variant",
];

/// TypeScript `validateEffortOption`.
fn validate_effort_option(
    target: &Value,
    descriptor: &Value,
    spec: &OptionSpec,
    value: &Value,
) -> Result<(), GatewayError> {
    let provider = target["provider"].as_str().unwrap_or_default();
    let Some(effort) = effort_text(value) else {
        return Err(unavailable_option(target, spec.key, &[]));
    };
    let advertised = descriptor
        .get("supportedReasoningEfforts")
        .filter(|v| v.is_array())
        .map(|v| str_list(v, "value"));
    let supports_auto = effort == AUTO_EFFORT_VALUE
        && auto_capable(provider)
        && advertised.as_ref().map_or(true, |list| {
            list.is_empty()
                || list
                    .iter()
                    .filter(|e| AUTO_EFFORT_ROUTING_LEVELS.contains(&e.as_str()))
                    .count()
                    >= 2
        });
    if supports_auto {
        return Ok(());
    }
    if let Some(list) = advertised.as_ref().filter(|l| !l.is_empty()) {
        if !list.contains(&effort) {
            return Err(unavailable_option(target, &effort, list));
        }
    }
    let effort_descriptors: Vec<&Value> = descriptor["optionDescriptors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| {
            o["type"] == "select"
                && o["id"]
                    .as_str()
                    .is_some_and(|id| DISCOVERED_EFFORT_OPTION_IDS.contains(&id))
        })
        .collect();
    for option in &effort_descriptors {
        let available = str_list(&option["options"], "id");
        if !available.contains(&effort) {
            return Err(unavailable_option(target, &effort, &available));
        }
    }
    if advertised.map_or(0, |l| l.len()) == 0 && effort_descriptors.is_empty() {
        let available = allowed_text(spec);
        if !available.contains(&effort) {
            return Err(unavailable_option(target, &effort, &available));
        }
    }
    Ok(())
}

/// TypeScript `validateKnownProviderOption`.
fn validate_known_option(
    target: &Value,
    descriptor: &Value,
    spec: &OptionSpec,
    value: &Value,
) -> Result<(), GatewayError> {
    match spec.validation {
        Validation::Effort => validate_effort_option(target, descriptor, spec, value),
        Validation::FastMode | Validation::ThinkingToggle => {
            let Some(on) = value.as_bool() else {
                return Err(unavailable_option(target, spec.key, &[]));
            };
            let capability = if spec.validation == Validation::FastMode {
                "supportsFastMode"
            } else {
                "supportsThinkingToggle"
            };
            if on && descriptor[capability] != true {
                return Err(unavailable_option(target, spec.key, &[]));
            }
            Ok(())
        }
        Validation::ContextWindow => {
            let available = str_list(&descriptor["contextWindowOptions"], "value");
            if available.contains(&js_string(value)) {
                return Ok(());
            }
            let has_auto_compact = descriptor["optionDescriptors"]
                .as_array()
                .is_some_and(|l| l.iter().any(|o| o["id"] == "autoCompactWindow"));
            let option_id = if target["provider"] == "claudeAgent"
                && spec.key == "contextWindow"
                && has_auto_compact
            {
                "autoCompactWindow"
            } else {
                spec.key
            };
            validate_discovered_option(target, descriptor, option_id, value)
        }
        Validation::NonEmptyString => {
            if value.as_str().map_or(true, |s| s.trim().is_empty()) {
                return Err(unavailable_option(target, spec.key, &[]));
            }
            let advertised = descriptor["optionDescriptors"]
                .as_array()
                .is_some_and(|l| l.iter().any(|o| o["id"] == spec.key));
            if advertised {
                validate_discovered_option(target, descriptor, spec.key, value)?;
            }
            Ok(())
        }
    }
}

/// TypeScript `validateAdvertisedOption`.
fn validate_advertised_options(target: &Value, descriptor: &Value) -> Result<(), GatewayError> {
    let provider = target["provider"].as_str().unwrap_or_default();
    for (option_id, value) in target["options"].as_object().into_iter().flatten() {
        match option_spec(provider, option_id) {
            Some(spec) => validate_known_option(target, descriptor, &spec, value)?,
            None => validate_discovered_option(target, descriptor, option_id, value)?,
        }
    }
    Ok(())
}

fn effort_error(target: &Value, issue: super::model_capabilities::EffortIssue) -> GatewayError {
    GatewayError::new(
        if issue.missing_model {
            "model_unavailable"
        } else {
            "model_option_unavailable"
        },
        issue.message,
        Some(json!({
            "provider": target["provider"],
            "model": target["model"],
            "optionKey": issue.option_key,
        })),
    )
}

fn unavailable(message: String, details: Value) -> GatewayError {
    GatewayError::new("provider_unavailable", message, Some(details))
}

/// Resolves `target` with the live availability of its provider (TypeScript
/// `resolveAutomationTarget` / `resolveAgentGatewayTarget`).
pub(super) async fn resolve(
    state: &Arc<AppState>,
    target: &Value,
    cwd: Option<&str>,
) -> Result<Value, GatewayError> {
    let provider = target["provider"].as_str().unwrap_or_default();
    let availabilities = load_provider_availabilities(state).await;
    resolve_with(state, target, availabilities.get(provider), cwd, false).await
}

/// TypeScript `resolveAgentGatewayTarget`. With `auto_effort`, a target that names no effort
/// gets "auto" when its model can choose one.
pub(super) async fn resolve_with(
    state: &Arc<AppState>,
    target: &Value,
    availability: Option<&ProviderAvailability>,
    cwd: Option<&str>,
    auto_effort: bool,
) -> Result<Value, GatewayError> {
    let provider = target["provider"].as_str().unwrap_or_default();
    let model = target["model"].as_str().unwrap_or_default();
    let requested_instance = target["instanceId"].as_str();
    let mut target_availability = availability.cloned();
    if let (Some(requested), Some(availability)) = (requested_instance, availability) {
        let Some(selected) = availability
            .instances
            .iter()
            .find(|i| i.instance_id == requested)
        else {
            return Err(unavailable(
                format!("Provider instance \"{requested}\" is not configured for provider \"{provider}\". Choose an instance from saint_capabilities providers[].instances[]."),
                json!({
                    "provider": provider,
                    "instanceId": requested,
                    "availableInstanceIds": availability
                        .instances
                        .iter()
                        .map(|i| i.instance_id.clone())
                        .collect::<Vec<_>>(),
                }),
            ));
        };
        if !selected.enabled {
            return Err(unavailable(
                format!("Provider instance \"{requested}\" is disabled in Saint settings."),
                json!({ "provider": provider, "instanceId": requested }),
            ));
        }
        target_availability = Some(ProviderAvailability {
            enabled: selected.enabled,
            available: selected.available,
            auth_status: selected.auth_status.clone(),
            message: None,
            instances: availability.instances.clone(),
        });
    }
    let catalog = load_provider_catalog(
        state,
        provider,
        target_availability.as_ref(),
        requested_instance,
        cwd,
    )
    .await;
    if !catalog.available {
        return Err(unavailable(
            catalog
                .error
                .clone()
                .unwrap_or_else(|| format!("Provider \"{provider}\" is unavailable.")),
            json!({
                "provider": provider,
                "enabled": catalog.enabled,
                "authStatus": catalog.auth_status,
            }),
        ));
    }
    let models = &catalog.models;
    let exact = models.iter().find(|m| m["slug"] == model);
    // The Claude picker can show a concrete resolved id for a discovered alias.
    let resolved: Vec<&Value> = if exact.is_none() && provider == "claudeAgent" {
        models
            .iter()
            .filter(|m| {
                m["slug"] != "default" && m["resolvedModel"].as_str().is_some_and(|r| !r.is_empty())
            })
            .collect()
    } else {
        Vec::new()
    };
    let exact_resolved: Vec<&Value> = resolved
        .iter()
        .copied()
        .filter(|m| m["resolvedModel"] == model)
        .collect();
    let unqualified: Vec<&Value> = if context_window_suffix(model).is_none() {
        resolved
            .iter()
            .copied()
            .filter(|m| {
                m["resolvedModel"]
                    .as_str()
                    .is_some_and(|r| strip_context_window_suffix(r) == model)
            })
            .collect()
    } else {
        Vec::new()
    };
    let matches = if exact_resolved.is_empty() {
        unqualified
    } else {
        exact_resolved
    };
    let descriptor = exact.or_else(|| (matches.len() == 1).then(|| matches[0]));
    // Capability claims come from discovery, never the agent's target input.
    let mut resolved_target = if provider == "claudeAgent" {
        let mut out = json!({ "provider": provider, "model": model });
        if let Some(instance) = target.get("instanceId") {
            out["instanceId"] = instance.clone();
        }
        if let Some(options) = target.get("options") {
            out["options"] = options.clone();
        }
        if let Some(auto) = descriptor
            .and_then(|d| d.get("supportsAutoMode"))
            .filter(|v| v.is_boolean())
        {
            out["supportsAutoMode"] = auto.clone();
        }
        out
    } else {
        target.clone()
    };
    if !models.is_empty() && descriptor.is_none() {
        return Err(GatewayError::new(
            "model_unavailable",
            format!("Model \"{model}\" is not available for {provider}. Use an exact slug from saint_capabilities."),
            Some(json!({
                "provider": provider,
                "requestedModel": model,
                "availableModels": models.iter().map(|m| m["slug"].clone()).collect::<Vec<_>>(),
            })),
        ));
    }
    let Some(descriptor) = descriptor else {
        let Some(default_model) = catalog.default_model else {
            return Err(unavailable(
                format!(
                    "Provider \"{provider}\" has no available model catalog or configured default."
                ),
                json!({ "provider": provider, "discoveryError": catalog.error }),
            ));
        };
        if model != default_model {
            return Err(GatewayError::new(
                "model_unavailable",
                format!("The {provider} model catalog is unavailable. Only its configured default \"{default_model}\" can be used safely; custom model \"{model}\" was not verified."),
                Some(json!({ "provider": provider, "requestedModel": model })),
            ));
        }
        validate_options_without_catalog(target)?;
        validate_model_selection_effort(&resolved_target, None, "Target")
            .map_err(|issue| effort_error(&resolved_target, issue))?;
        return Ok(resolved_target);
    };
    validate_advertised_options(target, descriptor)?;
    let mut caps = get_model_capabilities(provider, model);
    if let Some(descriptors) = descriptor.get("optionDescriptors").filter(|v| !v.is_null()) {
        caps["optionDescriptors"] = descriptors.clone();
    }
    if let Some(efforts) = descriptor["supportedReasoningEfforts"].as_array() {
        caps["reasoningEffortLevels"] = Value::Array(
            efforts
                .iter()
                .map(|e| {
                    json!({
                        "value": e["value"],
                        "label": e.get("label").filter(|l| !l.is_null()).unwrap_or(&e["value"]),
                    })
                })
                .collect(),
        );
    }
    let effort_key = primary_effort_option_key(provider);
    if auto_effort
        && resolved_target["options"].get(effort_key).is_none()
        && supports_auto_effort_routing(provider, &caps)
    {
        resolved_target["options"][effort_key] = json!(AUTO_EFFORT_VALUE);
    }
    validate_model_selection_effort(&resolved_target, Some(&caps), "Target")
        .map_err(|issue| effort_error(&resolved_target, issue))?;
    // An explicit Claude window reaches the runtime with the concrete model whose capabilities
    // were discovered.
    let explicit_window = target["options"].get("autoCompactWindow").is_some()
        || target["options"].get("contextWindow").is_some();
    if let Some(resolved_model) = descriptor["resolvedModel"]
        .as_str()
        .filter(|r| !r.is_empty())
    {
        if provider == "claudeAgent"
            && explicit_window
            && strip_context_window_suffix(resolved_model) != model
        {
            let suffix = if context_window_suffix(model).as_deref() == Some("1m")
                && context_window_suffix(resolved_model).is_none()
            {
                "[1m]"
            } else {
                ""
            };
            let mut out = resolved_target;
            out["model"] = json!(format!("{resolved_model}{suffix}"));
            return Ok(out);
        }
    }
    Ok(resolved_target)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn rules_json(rules: &[OptionRule]) -> Value {
        Value::Array(rules.iter().map(OptionRule::to_json).collect())
    }

    #[test]
    fn options_are_checked_like_typescript() {
        let vectors: Value = serde_json::from_str(include_str!("target.test.json")).unwrap();
        for case in vectors["options"].as_array().unwrap() {
            let target = &case["target"];
            let got = match case["descriptor"].is_null() {
                true => validate_options_without_catalog(target),
                false => validate_advertised_options(target, &case["descriptor"]),
            };
            assert_eq!(
                got.err().map(|e| e.message),
                case["error"].as_str().map(ToString::to_string),
                "{target}"
            );
        }
        for case in vectors["rules"].as_array().unwrap() {
            let provider = case["provider"].as_str().unwrap();
            assert_eq!(
                rules_json(&model_option_rules(provider, &case["model"])),
                case["rules"],
                "{provider} {}",
                case["model"]
            );
        }
        for case in vectors["guidance"].as_array().unwrap() {
            let catalog = ProviderCatalog {
                provider: case["provider"].as_str().unwrap().to_string(),
                default_model: provider_default_model(case["provider"].as_str().unwrap()),
                models: case["models"].as_array().cloned().unwrap(),
                instances: Vec::new(),
                enabled: true,
                available: case["available"] == true,
                auth_status: None,
                source: None,
                error: None,
            };
            let mut expected = case["guidance"].clone();
            expected["modelValueSource"] = json!("providers[].models[].slug");
            assert_eq!(
                target_option_guidance(&catalog),
                expected,
                "{}",
                case["provider"]
            );
        }
    }

    #[test]
    fn the_summary_lists_the_options_of_each_model() {
        let mut catalog = ProviderCatalog {
            provider: "opencode".into(),
            default_model: None,
            models: (0..SUMMARY_MODELS_MAX + 5)
                .map(|n| json!({ "slug": format!("m-{n}"), "name": "Long display name" }))
                .collect(),
            instances: vec![],
            enabled: true,
            available: true,
            auth_status: None,
            source: None,
            error: None,
        };
        let summary = target_summary(&catalog);
        assert_eq!(summary["models"].as_array().unwrap().len(), SUMMARY_MODELS_MAX);
        assert_eq!(summary["models"][0], json!({ "slug": "m-0", "options": {} }));
        assert_eq!((&summary["moreModels"], &summary["customOptions"]), (&json!(5), &json!(["agent"])));

        catalog.provider = "claudeAgent".into();
        catalog.models = vec![json!({
            "slug": "opus",
            "supportedReasoningEfforts": [{ "value": "low" }, { "value": "high" }],
            "optionDescriptors": [
                { "id": "fastMode", "type": "boolean" },
                { "id": "autoCompactWindow", "type": "select", "options": [{ "id": "200k" }, { "id": "1m" }] },
            ],
        })];
        assert_eq!(
            target_summary(&catalog)["models"][0]["options"],
            // `fastMode` is accepted but not advertised, as in the full rules.
            json!({ "effort": ["low", "high"], "autoCompactWindow": ["200k", "1m"] })
        );
    }

    /// Every provider unavailable except Antigravity, whose status lists one model.
    pub(in crate::agent_gateway) fn seed_statuses(state: &AppState) {
        let rows: Vec<Value> = PROVIDER_KINDS
            .iter()
            .map(|provider| {
                let agy = *provider == "antigravity";
                json!({
                    "provider": provider,
                    "driver": provider,
                    "instanceId": provider,
                    "available": agy,
                    "authStatus": if *provider == "claudeAgent" { "unauthenticated" } else { "authenticated" },
                    "message": if agy { Value::Null } else { json!(format!("{provider} is missing.")) },
                    "models": if agy { json!([{ "slug": "Gemini 3.1 Pro", "name": "Gemini 3.1 Pro", "supportedReasoningEfforts": [{ "value": "low" }, { "value": "medium" }, { "value": "high" }], "defaultReasoningEffort": "medium" }]) } else { json!([]) },
                })
            })
            .collect();
        *state.provider_statuses_cache.write().unwrap() =
            Some((std::time::Instant::now(), Value::Array(rows)));
    }

    #[tokio::test]
    async fn capabilities_and_targets_follow_live_provider_state() {
        use crate::agent_gateway::flow_tools::tests::{body_of, call_as, running, text_of};
        let (state, tmp) = crate::rpc::features::tests::test_state();
        running(&state, "t-1", "t-1:turn");
        assert_eq!(
            text_of(&call_as(&state, "t-1", "saint_capabilities", json!({})).await),
            "Project \"p-1\" was not found."
        );
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            let now = crate::rpc::features::now_iso();
            db.upsert_project(
                "p-1",
                "project",
                "Docs",
                "/tmp/saint-docs",
                None,
                "[]",
                false,
                None,
                &now,
                &now,
            )
            .unwrap();
        }
        seed_statuses(&state);
        let summary = body_of(&call_as(&state, "t-1", "saint_capabilities", json!({})).await);
        assert_eq!(summary["limits"]["maxThreadsPerOperation"], 20);
        assert_eq!(summary["targetConstruction"], Value::Null);
        let providers = summary["providers"].as_array().unwrap();
        assert_eq!(providers.len(), 4);
        assert_eq!(providers[0]["provider"], "codex");
        assert_eq!(providers[0]["available"], false);
        assert_eq!(providers[0]["error"], "codex is missing.");
        assert_eq!(providers[0]["instances"][0]["displayName"], "Codex");
        assert_eq!(providers[1]["error"], "claudeAgent is missing.");
        let agy = providers
            .iter()
            .find(|p| p["provider"] == "antigravity")
            .unwrap();
        assert_eq!(agy["available"], true);
        // Every value the summary lists makes a target that resolves.
        let listed = &agy["models"][0];
        assert_eq!(
            listed,
            &json!({ "slug": "Gemini 3.1 Pro", "options": { "reasoningEffort": ["low", "medium", "high"] } })
        );
        for effort in listed["options"]["reasoningEffort"].as_array().unwrap() {
            let target = json!({ "provider": "antigravity", "model": listed["slug"], "options": { "reasoningEffort": effort } });
            assert_eq!(resolve(&state, &target, None).await.unwrap(), target);
        }

        // One provider by name gives its full catalog and rules.
        let one = |provider: &str| json!({ "provider": provider });
        assert_eq!(
            text_of(&call_as(&state, "t-1", "saint_capabilities", one("gemini")).await),
            "Argument \"provider\" must be one of: codex, claudeAgent, antigravity, opencode."
        );
        let codex = body_of(&call_as(&state, "t-1", "saint_capabilities", one("codex")).await);
        assert_eq!(codex["providers"].as_array().unwrap().len(), 1);
        assert_eq!(codex["targetConstruction"]["codex"]["exampleTarget"], Value::Null);
        let body = body_of(&call_as(&state, "t-1", "saint_capabilities", one("antigravity")).await);
        assert_eq!(body["providers"][0]["models"][0]["name"], "Gemini 3.1 Pro");
        let guidance = &body["targetConstruction"]["antigravity"];
        assert_eq!(guidance["modelValueSource"], "providers[].models[].slug");
        assert_eq!(guidance["exampleTarget"]["model"], "Gemini 3.1 Pro");
        assert_eq!(
            guidance["exampleTarget"]["options"],
            json!({ "reasoningEffort": "medium" })
        );

        let target = |model: &str, options: Value| json!({ "provider": "antigravity", "model": model, "options": options });
        assert_eq!(
            resolve(
                &state,
                &target("Gemini 3.1 Pro", json!({ "reasoningEffort": "high" })),
                None
            )
            .await
            .unwrap(),
            target("Gemini 3.1 Pro", json!({ "reasoningEffort": "high" }))
        );
        let missing = resolve(&state, &target("Gemini 3.1 Pro", json!({})), None)
            .await
            .unwrap_err();
        assert_eq!(
            (missing.code, missing.message.as_str()),
            (
                "model_option_unavailable",
                "Target: Select a reasoning effort (reasoningEffort) for antigravity/Gemini 3.1 Pro."
            )
        );
        let unknown = resolve(&state, &target("Gemini 9", json!({})), None)
            .await
            .unwrap_err();
        assert_eq!(unknown.code, "model_unavailable");
        let instance = resolve(
            &state,
            &json!({ "provider": "antigravity", "instanceId": "antigravity_2", "model": "Gemini 3.1 Pro" }),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(
            instance.message,
            "Provider instance \"antigravity_2\" is not configured for provider \"antigravity\". Choose an instance from saint_capabilities providers[].instances[]."
        );
        let codex = resolve(
            &state,
            &json!({ "provider": "codex", "model": "gpt-6-astra" }),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(
            (codex.code, codex.message.as_str()),
            ("provider_unavailable", "codex is missing.")
        );
        let _ = std::fs::remove_dir_all(tmp);
    }
}
