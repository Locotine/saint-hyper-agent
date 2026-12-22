//! Static model capabilities and the effort rule of `@saint/shared/model`:
//! `getModelCapabilities`, `getProviderOptionDescriptors` and `validateModelSelectionEffort`.
//! `model_capabilities.json` is generated from `@saint/contracts` (`MODEL_CAPABILITIES_INDEX`,
//! `MODEL_SLUG_ALIASES_BY_PROVIDER`, the Claude model catalog and the effort ladders).

use std::sync::OnceLock;

use serde_json::{json, Map, Value};

/// TypeScript `AUTO_EFFORT_VALUE`.
pub(super) const AUTO_EFFORT_VALUE: &str = "auto";
/// TypeScript `AUTO_EFFORT_ROUTING_LEVELS`.
pub(super) const AUTO_EFFORT_ROUTING_LEVELS: [&str; 4] = ["low", "medium", "high", "xhigh"];

fn data() -> &'static Value {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| {
        serde_json::from_str(include_str!("model_capabilities.json"))
            .expect("model_capabilities.json is valid JSON")
    })
}

/// The provider-contract effort ladder of `provider` (`CODEX_REASONING_EFFORT_OPTIONS`, ...).
pub(super) fn contract_efforts(provider: &str) -> Vec<Value> {
    data()["efforts"][provider]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn empty_capabilities() -> Value {
    json!({
        "reasoningEffortLevels": [],
        "supportsFastMode": false,
        "supportsThinkingToggle": false,
        "contextWindowOptions": [],
        "promptInjectedEffortLevels": [],
    })
}

/// `[1m]`-style suffix of a Claude model id, lowercased (`getClaudeContextWindowSuffix`).
pub(super) fn context_window_suffix(model: &str) -> Option<String> {
    let rest = model.strip_suffix(']')?;
    let open = rest.rfind('[')?;
    let inner = &rest[open + 1..];
    (!inner.is_empty() && !inner.contains(']')).then(|| inner.to_lowercase())
}

/// `stripClaudeContextWindowSuffix`.
pub(super) fn strip_context_window_suffix(model: &str) -> &str {
    match context_window_suffix(model) {
        Some(_) => &model[..model.rfind('[').unwrap_or(model.len())],
        None => model,
    }
}

/// Tokens of an explicit auto-compact window (TypeScript `resolveSelectedClaudeAutoCompactWindow`).
/// The model's own window is `None`, so Claude Code applies its tuning and user settings.
pub(crate) fn claude_auto_compact_window(model: &str, selected: &str) -> Option<u64> {
    let caps = get_model_capabilities("claudeAgent", model);
    let option = caps["autoCompactWindowOptions"]
        .as_array()?
        .iter()
        .find(|option| option["value"] == selected)?;
    if option["isDefault"] == true {
        return None;
    }
    match selected {
        "200k" => Some(200_000),
        "1m" => Some(1_000_000),
        _ => None,
    }
}

/// TypeScript `resolveApiModelId`: an explicit 1M window is part of the model id.
pub(crate) fn claude_api_model_id(model: &str, window: Option<u64>) -> String {
    if window == Some(1_000_000) && context_window_suffix(model).is_none() {
        format!("{model}[1m]")
    } else {
        model.to_string()
    }
}

/// TypeScript `normalizeModelSlug`.
fn normalize_model_slug(model: &str, provider: &str) -> Option<String> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return None;
    }
    let scoped = if provider == "claudeAgent" {
        strip_context_window_suffix(trimmed)
    } else if provider == "devin"
        && trimmed == trimmed.to_lowercase()
        && trimmed.ends_with("-medium")
    {
        &trimmed[..trimmed.len() - "-medium".len()]
    } else {
        trimmed
    };
    let normalized = data()["aliases"][provider][scoped.to_lowercase()]
        .as_str()
        .unwrap_or(scoped)
        .to_string();
    Some(
        if provider == "claudeAgent" && context_window_suffix(trimmed).as_deref() == Some("1m") {
            format!("{normalized}[1m]")
        } else {
            normalized
        },
    )
}

/// `CLAUDE_FAMILY_MODEL_PATTERN`: `claude-<family>-<major>[-<minor>][-<date>]`.
fn claude_family_version(slug: &str) -> Option<(String, u32, u32)> {
    let slug = slug.trim().to_lowercase();
    let rest = slug.strip_prefix("claude-")?;
    let mut parts = rest.split('-');
    let family = parts.next()?;
    if !matches!(family, "fable" | "opus" | "sonnet" | "haiku") {
        return None;
    }
    let digits = |s: &str, max: usize| {
        (!s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u32>().ok())
            .flatten()
    };
    let major = digits(parts.next()?, 2)?;
    let rest: Vec<&str> = parts.collect();
    let minor = match rest.as_slice() {
        [] => 0,
        [one] if one.len() == 8 => {
            digits(one, 8)?;
            0
        }
        [one] => digits(one, 2)?,
        [one, date] if date.len() == 8 => {
            digits(date, 8)?;
            digits(one, 2)?
        }
        _ => return None,
    };
    Some((family.to_string(), major, minor))
}

/// TypeScript `resolveNewestKnownClaudeFamilyModel`.
fn newest_known_claude_family_model(model: &str) -> Option<String> {
    let normalized = normalize_model_slug(model, "claudeAgent")?;
    let slug = strip_context_window_suffix(&normalized).to_string();
    let catalog: Vec<&str> = data()["claudeCatalog"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if catalog.contains(&slug.as_str()) {
        return None;
    }
    let (family, major, minor) = claude_family_version(&slug)?;
    let mut newest: Option<(&str, u32, u32)> = None;
    for candidate in &catalog {
        let Some((f, ma, mi)) = claude_family_version(candidate) else {
            continue;
        };
        if f == family && newest.map_or(true, |(_, nma, nmi)| (ma, mi) > (nma, nmi)) {
            newest = Some((candidate, ma, mi));
        }
    }
    let (newest_slug, nma, nmi) = newest?;
    ((major, minor) > (nma, nmi)).then(|| newest_slug.to_string())
}

/// TypeScript `resolveGrokEffortFamily`.
fn grok_effort_family(model: &str) -> &'static str {
    let slug = model.trim().to_lowercase();
    let version = slug.find("grok-").and_then(|at| {
        let rest = &slug[at + 5..];
        let major_end = rest.find(|c: char| !c.is_ascii_digit())?;
        let major: u32 = rest[..major_end].parse().ok()?;
        let after = rest[major_end..].strip_prefix('.')?;
        let minor_end = after
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after.len());
        let minor: u32 = after[..minor_end].parse().ok()?;
        Some((major, minor))
    });
    let versioned = version.is_some_and(|(ma, mi)| ma > 4 || (ma == 4 && mi >= 5));
    if !versioned
        && (slug.contains("build")
            || slug.contains("code-fast")
            || slug == "grok-4"
            || slug == "grok-4.3"
            || slug.starts_with("grok-4.3-"))
    {
        return "build";
    }
    match version {
        None => "build",
        Some((ma, mi)) if ma < 4 || (ma == 4 && mi <= 3) => "build",
        Some((4, 5)) => "4.5",
        Some(_) => "4.6",
    }
}

fn antigravity_gemini_capabilities(xhigh: bool) -> Value {
    let mut levels = vec![
        json!({ "value": "low", "label": "Low" }),
        json!({ "value": "medium", "label": "Medium", "isDefault": true }),
        json!({ "value": "high", "label": "High" }),
    ];
    if xhigh {
        levels.push(json!({ "value": "xhigh", "label": "Extra High" }));
    }
    json!({
        "reasoningEffortLevels": levels,
        "supportsFastMode": true,
        "supportsThinkingToggle": false,
        "contextWindowOptions": [],
        "promptInjectedEffortLevels": [],
    })
}

/// JavaScript `/\b<word>\b/i`: `word` between ASCII word boundaries.
fn has_word(haystack: &str, word: &str) -> bool {
    let lower = haystack.to_ascii_lowercase();
    let word_char = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    lower.match_indices(word).any(|(at, _)| {
        !word_char(lower[..at].chars().next_back())
            && !word_char(lower[at + word.len()..].chars().next())
    })
}

/// TypeScript `getModelCapabilities`.
pub(super) fn get_model_capabilities(provider: &str, model: &str) -> Value {
    let normalized = normalize_model_slug(model, provider);
    let slug = match (&normalized, provider) {
        (Some(n), "claudeAgent") => Some(strip_context_window_suffix(n).to_string()),
        (n, _) => n.clone(),
    };
    let index = &data()["index"][provider];
    if let Some(slug) = &slug {
        if let Some(caps) = index.get(slug.as_str()) {
            return caps.clone();
        }
        // `/^gemini\b/iu`.
        let starts_gemini = slug.to_ascii_lowercase().starts_with("gemini")
            && !slug[6..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
        if provider == "antigravity" && starts_gemini {
            return antigravity_gemini_capabilities(
                has_word(slug, "neon") || has_word(slug, "hydrogen"),
            );
        }
        if provider == "grok" {
            let grok = &data()["index"]["grok"];
            let caps = match grok_effort_family(slug) {
                "build" => grok.get("grok-build"),
                "4.5" => grok.get("grok-4.5").or_else(|| grok.get("grok-4.6")),
                _ => grok.get("grok-4.6"),
            };
            return caps.cloned().unwrap_or_else(empty_capabilities);
        }
        if provider == "claudeAgent" {
            if let Some(newest) = newest_known_claude_family_model(slug) {
                return data()["index"]["claudeAgent"]
                    .get(newest.as_str())
                    .cloned()
                    .unwrap_or_else(empty_capabilities);
            }
        }
    }
    empty_capabilities()
}

fn values_of(list: &Value, key: &str) -> Vec<String> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry[key].as_str().map(ToString::to_string))
        .collect()
}

/// TypeScript `supportsAutoEffortRouting`.
pub(super) fn supports_auto_effort_routing(provider: &str, caps: &Value) -> bool {
    if !matches!(provider, "codex" | "claudeAgent" | "antigravity") {
        return false;
    }
    let injected: Vec<&str> = caps["promptInjectedEffortLevels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    values_of(&caps["reasoningEffortLevels"], "value")
        .iter()
        .filter(|v| {
            AUTO_EFFORT_ROUTING_LEVELS.contains(&v.as_str()) && !injected.contains(&v.as_str())
        })
        .count()
        >= 2
}

/// TypeScript `reasoningDescriptorId` / `getPrimaryEffortOptionKey`.
pub(super) fn primary_effort_option_key(provider: &str) -> &'static str {
    match provider {
        "claudeAgent" => "effort",
        "opencode" => "variant",
        "pi" | "omp" => "thinkingLevel",
        _ => "reasoningEffort",
    }
}

fn select_descriptor(id: &str, label: &str, options: &Value, with_description: bool) -> Value {
    let mut entries = Vec::new();
    let mut current = None;
    for option in options.as_array().into_iter().flatten() {
        let mut entry = Map::new();
        entry.insert("id".into(), option["value"].clone());
        entry.insert("label".into(), option["label"].clone());
        if with_description {
            if let Some(description) = option["description"].as_str().filter(|s| !s.is_empty()) {
                entry.insert("description".into(), json!(description));
            }
        }
        if option["isDefault"] == true {
            entry.insert("isDefault".into(), json!(true));
            current.get_or_insert_with(|| option["value"].clone());
        }
        entries.push(Value::Object(entry));
    }
    let mut descriptor = json!({ "id": id, "label": label, "type": "select", "options": entries });
    if let Some(current) = current {
        descriptor["currentValue"] = current;
    }
    descriptor
}

/// TypeScript `legacyCapabilityDescriptors`.
fn legacy_descriptors(provider: &str, caps: &Value) -> Vec<Value> {
    let primary = if provider == "opencode" {
        caps.get("variantOptions").cloned().unwrap_or(json!([]))
    } else {
        caps["reasoningEffortLevels"].clone()
    };
    let mut descriptors = Vec::new();
    if primary.as_array().is_some_and(|a| !a.is_empty()) {
        let label = if provider == "opencode" {
            "Variant"
        } else {
            "Reasoning"
        };
        let mut descriptor =
            select_descriptor(primary_effort_option_key(provider), label, &primary, true);
        if caps["promptInjectedEffortLevels"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
        {
            descriptor["promptInjectedValues"] = caps["promptInjectedEffortLevels"].clone();
        }
        descriptors.push(descriptor);
    }
    if caps["contextWindowOptions"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
    {
        descriptors.push(select_descriptor(
            "contextWindow",
            "Context Window",
            &caps["contextWindowOptions"],
            false,
        ));
    }
    if caps["autoCompactWindowOptions"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
    {
        descriptors.push(select_descriptor(
            "autoCompactWindow",
            "Auto-compact",
            &caps["autoCompactWindowOptions"],
            false,
        ));
    }
    if caps["supportsFastMode"] == true {
        descriptors.push(json!({ "id": "fastMode", "label": "Fast Mode", "type": "boolean" }));
    }
    if caps["supportsThinkingToggle"] == true {
        descriptors.push(
            json!({ "id": "thinking", "label": "Thinking", "type": "boolean", "currentValue": true }),
        );
    }
    descriptors
}

/// TypeScript `getProviderOptionDescriptors` without selections.
pub(super) fn provider_option_descriptors(provider: &str, caps: &Value) -> Vec<Value> {
    let descriptors = match caps.get("optionDescriptors").and_then(Value::as_array) {
        Some(list) => list.clone(),
        None => legacy_descriptors(provider, caps),
    };
    descriptors
        .into_iter()
        .filter(|d| !(provider == "claudeAgent" && d["id"] == "fastMode"))
        .map(|mut d| {
            if provider == "claudeAgent" && d["type"] == "select" && d["id"] == "effort" {
                if let Some(options) = d["options"].as_array_mut() {
                    options.retain(|o| o["id"] != "default");
                }
                if d["currentValue"] == "default" {
                    d.as_object_mut().map(|o| o.remove("currentValue"));
                }
            }
            let auto_capable = matches!(
                (provider, d["id"].as_str()),
                ("codex", Some("reasoningEffort"))
                    | ("claudeAgent", Some("effort"))
                    | ("antigravity", Some("reasoningEffort"))
            );
            if d["type"] == "select"
                && auto_capable
                && supports_auto_effort_routing(provider, caps)
                && !d["options"]
                    .as_array()
                    .is_some_and(|o| o.iter().any(|o| o["id"] == AUTO_EFFORT_VALUE))
            {
                let mut options = vec![json!({
                    "id": AUTO_EFFORT_VALUE,
                    "label": "Auto",
                    "description": "Matches effort to task complexity and escalates after errors",
                })];
                options.extend(d["options"].as_array().cloned().unwrap_or_default());
                d["options"] = json!(options);
            }
            d
        })
        .collect()
}

/// TypeScript `providerOptionSelectionValue` for a string: numbers read as their text.
fn string_option(selection: &Value, id: &str) -> Option<String> {
    match selection["options"].get(id)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .map(|_| super::inline_visual_spec::js_number(n.as_f64().unwrap_or_default())),
        _ => None,
    }
}

fn trimmed(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// A failed `validateModelSelectionEffort`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EffortIssue {
    pub missing_model: bool,
    pub option_key: Option<String>,
    pub message: String,
}

/// TypeScript `validateModelSelectionEffort`. `caps` defaults to the static capabilities.
pub(super) fn validate_model_selection_effort(
    selection: &Value,
    caps: Option<&Value>,
    context_label: &str,
) -> Result<(), EffortIssue> {
    let provider = selection["provider"].as_str().unwrap_or_default();
    let model = selection["model"].as_str().unwrap_or_default();
    let prefix = format!("{context_label}: ");
    if model.trim().is_empty() {
        return Err(EffortIssue {
            missing_model: true,
            option_key: Some(primary_effort_option_key(provider).to_string()),
            message: format!("{prefix}Select a model before continuing."),
        });
    }
    if provider == "opencode" {
        return Ok(());
    }
    let static_caps;
    let caps = match caps {
        Some(caps) => caps,
        None => {
            static_caps = get_model_capabilities(provider, model);
            &static_caps
        }
    };
    let primary_key = primary_effort_option_key(provider);
    let descriptors = provider_option_descriptors(provider, caps);
    let Some(primary) = descriptors.iter().find(|d| {
        d["type"] == "select"
            && d["id"] == primary_key
            && d["options"].as_array().is_some_and(|o| !o.is_empty())
    }) else {
        return Ok(());
    };
    let id = primary["id"].as_str().unwrap_or(primary_key);
    let value = trimmed(string_option(selection, id))
        .or_else(|| trimmed(string_option(selection, primary_key)))
        .or_else(|| {
            (provider == "devin")
                .then(|| trimmed(string_option(selection, "modelVariant")))
                .flatten()
        });
    if value.is_none() {
        return Err(EffortIssue {
            missing_model: false,
            option_key: Some(id.to_string()),
            message: format!("{prefix}Select a reasoning effort ({id}) for {provider}/{model}."),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_and_effort_rules_match_typescript() {
        let vectors: Value =
            serde_json::from_str(include_str!("model_capabilities.test.json")).unwrap();
        for case in vectors.as_array().unwrap() {
            let provider = case["provider"].as_str().unwrap();
            let model = case["model"].as_str().unwrap();
            assert_eq!(
                get_model_capabilities(provider, model),
                case["caps"],
                "{provider}/{model}"
            );
            let selection =
                json!({ "provider": provider, "model": model, "options": case["options"] });
            let got = validate_model_selection_effort(&selection, None, "Target")
                .err()
                .map(|e| e.message);
            assert_eq!(
                got.as_deref(),
                case["effortError"].as_str(),
                "{provider}/{model} {}",
                case["options"]
            );
        }
    }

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
}
