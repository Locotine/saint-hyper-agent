use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

/// Mirrors `ProviderKind` in `packages/contracts/src/orchestration.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProviderKind {
    Codex,
    ClaudeAgent,
    Cursor,
    Devin,
    #[serde(alias = "gemini")]
    Antigravity,
    Grok,
    Droid,
    #[serde(alias = "kilo")]
    Opencode,
    Pi,
    Omp,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ProviderKind::Codex => "codex",
            ProviderKind::ClaudeAgent => "claudeAgent",
            ProviderKind::Cursor => "cursor",
            ProviderKind::Devin => "devin",
            ProviderKind::Antigravity => "antigravity",
            ProviderKind::Grok => "grok",
            ProviderKind::Droid => "droid",
            ProviderKind::Opencode => "opencode",
            ProviderKind::Pi => "pi",
            ProviderKind::Omp => "omp",
        }
    }
}

/// Mirrors `RuntimeMode` in `packages/contracts/src/orchestration.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeMode {
    ApprovalRequired,
    Auto,
    FullAccess,
}

/// Mirrors `ModelSelection` in `packages/contracts/src/orchestration.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelection {
    pub provider: ProviderKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_auto_mode: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ModelSelectionEffortError {
    #[error("{0}")]
    MissingModel(String),
    #[error("{message}")]
    MissingEffort { option_key: String, message: String },
}

/// Primary option key storing reasoning effort / thinking level per provider.
pub fn get_primary_effort_option_key(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::ClaudeAgent => "effort",
        ProviderKind::Opencode => "variant",
        ProviderKind::Pi | ProviderKind::Omp => "thinkingLevel",
        ProviderKind::Codex
        | ProviderKind::Cursor
        | ProviderKind::Devin
        | ProviderKind::Antigravity
        | ProviderKind::Grok
        | ProviderKind::Droid => "reasoningEffort",
    }
}

/// Validates that `selection` has a non-empty model and, when `requires_effort`
/// is true (and provider is not `opencode`), an explicit non-empty effort string.
pub fn validate_model_selection_effort(
    selection: &ModelSelection,
    requires_effort: bool,
    context_label: Option<&str>,
) -> Result<(), ModelSelectionEffortError> {
    let prefix = context_label
        .map(|label| format!("{label}: "))
        .unwrap_or_default();
    if selection.model.trim().is_empty() {
        return Err(ModelSelectionEffortError::MissingModel(format!(
            "{prefix}Select a model before continuing."
        )));
    }
    if !requires_effort || selection.provider == ProviderKind::Opencode {
        return Ok(());
    }
    let key = get_primary_effort_option_key(selection.provider);
    let value = selection
        .options
        .as_ref()
        .and_then(|opts| opts.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if value.is_none() {
        return Err(ModelSelectionEffortError::MissingEffort {
            option_key: key.to_string(),
            message: format!(
                "{prefix}Select a reasoning effort ({key}) for {:?}/{}.",
                selection.provider, selection.model
            ),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trips_model_selection_json() {
        let raw = json!({
            "provider": "claudeAgent",
            "instanceId": "claudeAgent",
            "model": "claude-opus-4-8",
            "options": { "effort": "auto" },
            "supportsAutoMode": true
        });
        let decoded: ModelSelection = serde_json::from_value(raw.clone()).expect("decode");
        assert_eq!(decoded.provider, ProviderKind::ClaudeAgent);
        assert_eq!(decoded.model, "claude-opus-4-8");
        assert_eq!(decoded.supports_auto_mode, Some(true));
        let reencoded = serde_json::to_value(&decoded).expect("encode");
        assert_eq!(reencoded, raw);
    }

    #[test]
    fn validates_required_effort_by_provider() {
        let missing = ModelSelection {
            provider: ProviderKind::Codex,
            instance_id: None,
            model: "gpt-5.4".to_string(),
            options: None,
            supports_auto_mode: None,
        };
        assert!(matches!(
            validate_model_selection_effort(&missing, true, Some("Flow")),
            Err(ModelSelectionEffortError::MissingEffort { option_key, .. }) if option_key == "reasoningEffort"
        ));
        assert!(validate_model_selection_effort(&missing, false, None).is_ok());

        let mut opts = Map::new();
        opts.insert("effort".to_string(), Value::String("auto".to_string()));
        let valid_claude = ModelSelection {
            provider: ProviderKind::ClaudeAgent,
            instance_id: None,
            model: "claude-opus-4-8".to_string(),
            options: Some(opts),
            supports_auto_mode: None,
        };
        assert!(validate_model_selection_effort(&valid_claude, true, None).is_ok());
    }
}
