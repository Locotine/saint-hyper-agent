//! Validates an exact provider/model target against live provider state (TypeScript
//! `resolveAgentGatewayTarget`): the instance must exist and be enabled, the provider must be
//! available, and the model must be one its live catalog lists. Option and effort checks run
//! where the target is used (`automation.create` / `automation.update`).

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::GatewayError;
use crate::rpc::server_and_provider::{
    cached_provider_statuses, load_settings, provider_instance_enabled,
};
use crate::rpc_ws::RpcOutcome;
use crate::AppState;

/// TypeScript `providerDefaultModel`: Pi and OMP have no safe default.
fn provider_default_model(provider: &str) -> Option<&'static str> {
    if matches!(provider, "pi" | "omp") {
        return None;
    }
    crate::rpc::features::flow_fallback_model(provider)
}

/// The `[1m]`-style suffix of a Claude model id (TypeScript `getClaudeContextWindowSuffix`).
fn context_window_suffix(model: &str) -> Option<String> {
    let rest = model.strip_suffix(']')?;
    let open = rest.rfind('[')?;
    let inner = &rest[open + 1..];
    (!inner.is_empty() && !inner.contains(']')).then(|| inner.to_ascii_lowercase())
}

fn strip_context_window_suffix(model: &str) -> &str {
    match context_window_suffix(model) {
        Some(_) => &model[..model.rfind('[').unwrap_or(model.len())],
        None => model,
    }
}

fn unavailable(message: String, details: Value) -> GatewayError {
    GatewayError::new("provider_unavailable", message, Some(details))
}

/// Why the provider cannot run anything right now, if it cannot (TypeScript
/// `loadAgentGatewayProviderCatalog`).
fn unavailable_reason(state: &AppState, provider: &str, instance: &str) -> Option<String> {
    if !provider_instance_enabled(&load_settings(state), provider, instance) {
        return Some(format!(
            "Provider \"{provider}\" is disabled in Saint settings."
        ));
    }
    let statuses = cached_provider_statuses(state, false);
    let status = statuses.as_array().and_then(|rows| {
        rows.iter()
            .find(|row| row["instanceId"] == instance)
            .or_else(|| rows.iter().find(|row| row["provider"] == provider))
    })?;
    let message = status["message"].as_str().map(ToString::to_string);
    if status["available"] == false {
        return Some(
            message.unwrap_or_else(|| format!("Provider \"{provider}\" is not available.")),
        );
    }
    if status["authStatus"] == "unauthenticated" {
        return Some(
            message.unwrap_or_else(|| format!("Provider \"{provider}\" is not authenticated.")),
        );
    }
    None
}

async fn list_models(state: &Arc<AppState>, target: &Value, cwd: Option<&str>) -> Vec<Value> {
    let mut payload = json!({ "provider": target["provider"] });
    if let Some(instance) = target["instanceId"].as_str() {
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
        RpcOutcome::Unary(Ok(result)) => result["models"].as_array().cloned().unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Returns the target to store, or why it cannot be used.
pub(super) async fn resolve(
    state: &Arc<AppState>,
    target: &Value,
    cwd: Option<&str>,
) -> Result<Value, GatewayError> {
    let provider = target["provider"].as_str().unwrap_or_default();
    let model = target["model"].as_str().unwrap_or_default();
    let instance = target["instanceId"].as_str().unwrap_or(provider);
    if let Some(requested) = target["instanceId"].as_str() {
        let settings = load_settings(state);
        let configured = requested == provider
            || settings["providerInstances"]
                .get(requested)
                .is_some_and(|row| {
                    row["driver"].as_str().or(row["provider"].as_str()) == Some(provider)
                });
        if !configured {
            return Err(unavailable(
                format!("Provider instance \"{requested}\" is not configured for provider \"{provider}\". Choose an instance from saint_capabilities providers[].instances[]."),
                json!({ "provider": provider, "instanceId": requested }),
            ));
        }
        if !provider_instance_enabled(&settings, provider, requested) {
            return Err(unavailable(
                format!("Provider instance \"{requested}\" is disabled in Saint settings."),
                json!({ "provider": provider, "instanceId": requested }),
            ));
        }
    }
    if let Some(reason) = unavailable_reason(state, provider, instance) {
        return Err(unavailable(reason, json!({ "provider": provider })));
    }
    let models = list_models(state, target, cwd).await;
    let default_model = provider_default_model(provider);
    if models.is_empty() {
        let Some(default_model) = default_model else {
            return Err(unavailable(
                format!(
                    "Provider \"{provider}\" has no available model catalog or configured default."
                ),
                json!({ "provider": provider, "discoveryError": Value::Null }),
            ));
        };
        if model != default_model {
            return Err(GatewayError::new(
                "model_unavailable",
                format!("The {provider} model catalog is unavailable. Only its configured default \"{default_model}\" can be used safely; custom model \"{model}\" was not verified."),
                Some(json!({ "provider": provider, "requestedModel": model })),
            ));
        }
        return Ok(target.clone());
    }
    let exact = models.iter().find(|m| m["slug"] == model);
    // The Claude picker can show a concrete resolved id for a discovered alias.
    let resolved: Vec<&Value> = if exact.is_none() && provider == "claudeAgent" {
        models
            .iter()
            .filter(|m| m["slug"] != "default" && m["resolvedModel"].is_string())
            .collect()
    } else {
        Vec::new()
    };
    let exact_resolved: Vec<&Value> = resolved
        .iter()
        .copied()
        .filter(|m| m["resolvedModel"] == model)
        .collect();
    let matches = if exact_resolved.is_empty() && context_window_suffix(model).is_none() {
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
        exact_resolved
    };
    let descriptor = exact.or_else(|| (matches.len() == 1).then(|| matches[0]));
    let Some(descriptor) = descriptor else {
        return Err(GatewayError::new(
            "model_unavailable",
            format!("Model \"{model}\" is not available for {provider}. Use an exact slug from saint_capabilities."),
            Some(json!({
                "provider": provider,
                "requestedModel": model,
                "availableModels": models.iter().map(|m| m["slug"].clone()).collect::<Vec<_>>(),
            })),
        ));
    };
    if provider != "claudeAgent" {
        return Ok(target.clone());
    }
    let mut resolved_target = json!({ "provider": provider, "model": model });
    if let Some(instance) = target.get("instanceId") {
        resolved_target["instanceId"] = instance.clone();
    }
    if let Some(options) = target.get("options") {
        resolved_target["options"] = options.clone();
    }
    if let Some(auto) = descriptor
        .get("supportsAutoMode")
        .filter(|v| v.is_boolean())
    {
        resolved_target["supportsAutoMode"] = auto.clone();
    }
    // An explicit Claude window reaches the runtime with the concrete model whose capabilities
    // were discovered.
    let explicit_window = target["options"].get("autoCompactWindow").is_some()
        || target["options"].get("contextWindow").is_some();
    if let Some(resolved_model) = descriptor["resolvedModel"].as_str() {
        if explicit_window && strip_context_window_suffix(resolved_model) != model {
            let suffix = if context_window_suffix(model).as_deref() == Some("1m")
                && context_window_suffix(resolved_model).is_none()
            {
                "[1m]"
            } else {
                ""
            };
            resolved_target["model"] = json!(format!("{resolved_model}{suffix}"));
        }
    }
    Ok(resolved_target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_context_window_suffixes_match_typescript() {
        assert_eq!(
            context_window_suffix("claude-opus-5-5[1M]").as_deref(),
            Some("1m")
        );
        assert_eq!(context_window_suffix("claude-opus-5-5"), None);
        assert_eq!(
            strip_context_window_suffix("claude-opus-5-5[1m]"),
            "claude-opus-5-5"
        );
        assert_eq!(strip_context_window_suffix("opus"), "opus");
    }

    #[test]
    fn pi_and_omp_have_no_safe_default_model() {
        assert_eq!(provider_default_model("pi"), None);
        assert_eq!(provider_default_model("omp"), None);
        assert_eq!(provider_default_model("codex"), Some("gpt-6-astra"));
    }
}
