//! Provider instances derived from settings (TypeScript `deriveProviderInstances` in
//! `@saint/shared/providerInstances`): the built-in default instance of every provider, the
//! legacy Codex accounts, then the explicit `providerInstances` entries.

use serde_json::{json, Map, Value};

/// TypeScript `BUILT_IN_PROVIDER_KINDS` (and `PROVIDER_KINDS` order).
pub(crate) const PROVIDER_KINDS: [&str; 4] = ["codex", "claudeAgent", "antigravity", "opencode"];

const PROVIDER_INSTANCE_ID_MAX_CHARS: usize = 64;
const CODEX_ACCOUNT_INSTANCE_PREFIX: &str = "codex_";
const UNRESOLVED_AUTOMATION_INSTANCE_PREFIX: &str = "saint_unresolved_automation_";
const LEGACY_CODEX_ACCOUNT_IDENTITY_KEYS: [&str; 3] = ["accountId", "homePath", "shadowHomePath"];

/// One resolved provider instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderInstance {
    pub instance_id: String,
    pub driver: String,
    pub display_name: String,
    pub enabled: bool,
    pub is_default: bool,
}

/// The variables set for an account, as TypeScript `materializeProviderInstanceEnvironment`.
/// Older settings keep them as an object inside the account's config.
pub(crate) fn environment(settings: &Value, instance_id: &str) -> Vec<(String, String)> {
    let instance = &settings["providerInstances"][instance_id];
    let mut out: Vec<(String, String)> = Vec::new();
    let mut set = |name: &str, value: &Value| {
        let name = name.trim();
        let Some(value) = value.as_str() else {
            return;
        };
        if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
            return;
        }
        out.retain(|(key, _)| key != name);
        out.push((name.to_string(), value.to_string()));
    };
    for (name, value) in instance["config"]["environment"]
        .as_object()
        .into_iter()
        .flatten()
    {
        set(name, value);
    }
    for entry in instance["environment"].as_array().into_iter().flatten() {
        if entry["valueRedacted"] == true {
            continue;
        }
        set(entry["name"].as_str().unwrap_or_default(), &entry["value"]);
    }
    out
}

/// One variable of [`environment`].
pub(crate) fn environment_value(settings: &Value, instance_id: &str, name: &str) -> Option<String> {
    let found = environment(settings, instance_id)
        .into_iter()
        .find(|(key, _)| key == name);
    found
        .map(|(_, value)| value)
        .filter(|v| !v.trim().is_empty())
}

/// A server an OpenCode account names, by the settings of its address and its secret. The
/// secret always comes from where the address does, so one account's never goes to another
/// account's server.
pub(crate) fn opencode_server(
    settings: &Value,
    instance_id: &str,
    url: &str,
    secret: &str,
) -> Option<(String, Option<String>)> {
    let text = |config: &Value, key: &str| {
        let value = config[key].as_str().map(str::trim)?;
        (!value.is_empty()).then(|| value.to_string())
    };
    let own = &settings["providerInstances"][instance_id]["config"];
    let inherits = instance_id == "opencode" || !own.is_object();
    let config = if text(own, url).is_none() && inherits {
        &settings["providers"]["opencode"]
    } else {
        own
    };
    Some((text(config, url)?, text(config, secret)))
}

/// TypeScript `stableSlugHash`: FNV-1a over UTF-16 code units, in base 36, padded to 7.
fn stable_slug_hash(value: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for unit in value.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let mut digits = Vec::new();
    let mut n = hash;
    loop {
        digits.push(std::char::from_digit(n % 36, 36).unwrap_or('0'));
        n /= 36;
        if n == 0 {
            break;
        }
    }
    let text: String = digits.into_iter().rev().collect();
    format!("{text:0>7}")
}

/// TypeScript `slugCodexAccountId`.
fn slug_codex_account_id(account_id: &str) -> String {
    let mut slug = String::new();
    let mut in_run = false;
    for c in account_id.trim().chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            slug.push(c);
            in_run = false;
        } else if !in_run {
            slug.push('_');
            in_run = true;
        }
    }
    let mut collapsed = String::new();
    for c in slug.chars() {
        if !(c == '_' && collapsed.ends_with('_')) {
            collapsed.push(c);
        }
    }
    let trimmed = collapsed.trim_matches('_');
    if trimmed.is_empty() {
        "account".to_string()
    } else {
        trimmed.to_string()
    }
}

/// TypeScript `codexAccountInstanceId`.
pub(crate) fn codex_account_instance_id(account_id: &str) -> String {
    let normalized = account_id.trim();
    let slug = slug_codex_account_id(normalized);
    let raw = format!("{CODEX_ACCOUNT_INSTANCE_PREFIX}{slug}");
    if raw.encode_utf16().count() <= PROVIDER_INSTANCE_ID_MAX_CHARS && slug == normalized {
        return raw;
    }
    let hash = stable_slug_hash(normalized);
    let available =
        PROVIDER_INSTANCE_ID_MAX_CHARS - CODEX_ACCOUNT_INSTANCE_PREFIX.len() - 1 - hash.len();
    // The slug is ASCII, so bytes and UTF-16 units agree.
    let cut = &slug[..slug.len().min(available)];
    format!("{CODEX_ACCOUNT_INSTANCE_PREFIX}{cut}_{hash}")
}

fn text(value: &Value) -> String {
    value
        .as_str()
        .map(str::trim)
        .unwrap_or_default()
        .to_string()
}

fn config_record(raw: &Value) -> Map<String, Value> {
    raw["config"].as_object().cloned().unwrap_or_default()
}

/// TypeScript `conflictsWithDerivedCodexAccountIdentity`.
fn conflicts_with_codex_account(derived: &Value, explicit: &Value) -> bool {
    let derived_config = config_record(derived);
    let derived_account = text(derived_config.get("accountId").unwrap_or(&Value::Null));
    if derived["driver"] != "codex" || derived_account.is_empty() {
        return false;
    }
    if explicit["driver"] != "codex" {
        return true;
    }
    let explicit_config = config_record(explicit);
    for key in LEGACY_CODEX_ACCOUNT_IDENTITY_KEYS {
        let Some(value) = explicit_config.get(key) else {
            continue;
        };
        match value.as_str() {
            Some(s) if s.trim() == text(derived_config.get(key).unwrap_or(&Value::Null)) => {}
            _ => return true,
        }
    }
    explicit["environment"]
        .as_array()
        .is_some_and(|list| !list.is_empty())
}

/// TypeScript `deriveProviderInstanceConfigMap`, in insertion order. Explicit entries follow
/// the key order of the loaded settings object.
fn derive_config_map(settings: &Value) -> Vec<(String, Value)> {
    let mut merged: Vec<(String, Value)> = Vec::new();
    let set = |merged: &mut Vec<(String, Value)>, id: String, value: Value| match merged
        .iter_mut()
        .find(|(key, _)| *key == id)
    {
        Some(slot) => slot.1 = value,
        None => merged.push((id, value)),
    };
    for provider in PROVIDER_KINDS {
        let legacy = settings["providers"][provider].clone();
        set(
            &mut merged,
            provider.to_string(),
            json!({ "driver": provider, "enabled": legacy["enabled"] != false, "config": legacy }),
        );
    }
    let codex = &settings["providers"]["codex"];
    for account in codex["accounts"].as_array().into_iter().flatten() {
        let account_id = text(&account["id"]);
        if account_id.is_empty() || account_id == "default" {
            continue;
        }
        let label = text(&account["label"]);
        set(
            &mut merged,
            codex_account_instance_id(&account_id),
            json!({
                "driver": "codex",
                "displayName": if label.is_empty() { account_id.clone() } else { label },
                "enabled": codex["enabled"] != false,
                "config": {
                    "binaryPath": codex["binaryPath"],
                    "homePath": text(&account["homePath"]),
                    "shadowHomePath": text(&account["shadowHomePath"]),
                    "accountId": account_id,
                    "customModels": codex["customModels"],
                },
            }),
        );
    }
    for (id, explicit) in settings["providerInstances"]
        .as_object()
        .into_iter()
        .flatten()
    {
        let built_in = PROVIDER_KINDS.iter().find(|p| **p == id.as_str());
        if built_in.is_some_and(|driver| explicit["driver"] != *driver) {
            // Canonical built-in ids never route to another driver's runtime.
            continue;
        }
        let derived = merged
            .iter()
            .find(|(key, _)| key == id)
            .map(|(_, v)| v.clone());
        if let Some(derived) = &derived {
            if conflicts_with_codex_account(derived, explicit) {
                merged.retain(|(key, _)| key != id);
                continue;
            }
        }
        let value = match derived {
            Some(derived) if derived["driver"] == explicit["driver"] => {
                let mut value = derived.clone();
                for (key, v) in explicit.as_object().into_iter().flatten() {
                    value[key] = v.clone();
                }
                let mut config = config_record(&derived);
                config.extend(config_record(explicit));
                value["config"] = Value::Object(config);
                value
            }
            _ => explicit.clone(),
        };
        set(&mut merged, id.clone(), value);
    }
    merged
}

/// TypeScript `displayNameForInstance`.
fn display_name(instance_id: &str, driver: &str, raw: &Value) -> String {
    let explicit = text(&raw["displayName"]);
    if !explicit.is_empty() {
        return explicit;
    }
    if instance_id == driver {
        return match driver {
            "claudeAgent" => "Claude".to_string(),
            "opencode" => "OpenCode".to_string(),
            _ => {
                let mut chars = driver.chars();
                chars
                    .next()
                    .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())
                    .unwrap_or_default()
            }
        };
    }
    // `.replace(/[_-]+/g, " ").replace(/([a-z])([A-Z])/g, "$1 $2").replace(/\b\w/g, upper)`.
    let mut spaced = String::new();
    let mut previous: Option<char> = None;
    for c in instance_id.chars() {
        if c == '_' || c == '-' {
            if previous != Some(' ') {
                spaced.push(' ');
            }
            previous = Some(' ');
            continue;
        }
        if c.is_ascii_uppercase() && previous.is_some_and(|p| p.is_ascii_lowercase()) {
            spaced.push(' ');
        }
        spaced.push(c);
        previous = Some(c);
    }
    let word_char = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut out = String::new();
    let mut prev_word = false;
    for c in spaced.chars() {
        if word_char(c) && !prev_word {
            out.push(c.to_ascii_uppercase());
        } else {
            out.push(c);
        }
        prev_word = word_char(c);
    }
    out
}

/// The settings of one account, with what it takes over from its provider.
pub(crate) fn config_of(settings: &Value, instance_id: &str) -> Option<Value> {
    let all = derive_config_map(settings);
    let found = all.into_iter().find(|(id, _)| id == instance_id)?;
    Some(found.1["config"].clone())
}

/// TypeScript `deriveProviderInstances`.
pub(crate) fn derive_provider_instances(settings: &Value) -> Vec<ProviderInstance> {
    derive_config_map(settings)
        .into_iter()
        .filter(|(id, raw)| {
            !id.starts_with(UNRESOLVED_AUTOMATION_INSTANCE_PREFIX)
                && raw["driver"]
                    .as_str()
                    .is_some_and(|d| PROVIDER_KINDS.contains(&d))
        })
        .map(|(id, raw)| {
            let driver = raw["driver"].as_str().unwrap_or_default().to_string();
            ProviderInstance {
                display_name: display_name(&id, &driver, &raw),
                enabled: raw["enabled"] != false && raw["config"]["enabled"] != false,
                is_default: id == driver,
                instance_id: id,
                driver,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_accounts_environment_wins_over_its_older_form() {
        let settings = json!({ "providerInstances": { "work": {
            "config": { "environment": { "OLD": "1", "BOTH": "old" } },
            "environment": [
                { "name": " BOTH ", "value": "new", "sensitive": true },
                { "name": "EMPTY", "value": "" },
                { "name": "LOST", "value": "", "valueRedacted": true },
                { "name": "NOT=VALID", "value": "x" },
            ],
        } } });
        let pairs = [("OLD", "1"), ("BOTH", "new"), ("EMPTY", "")];
        let expected: Vec<_> = pairs.map(|(k, v)| (k.to_string(), v.to_string())).into();
        assert_eq!(environment(&settings, "work"), expected);
        assert_eq!(
            environment_value(&settings, "work", "BOTH").as_deref(),
            Some("new")
        );
        assert_eq!(environment_value(&settings, "work", "EMPTY"), None);
        assert!(environment(&settings, "other").is_empty());
    }

    #[test]
    fn codex_account_ids_match_typescript() {
        assert_eq!(codex_account_instance_id("work"), "codex_work");
        assert_eq!(codex_account_instance_id(" a b "), "codex_a_b_04m7u2a");
        assert_eq!(codex_account_instance_id("***"), "codex_account_1qr65e5");
        let long = "x".repeat(70);
        let id = codex_account_instance_id(&long);
        assert_eq!(id.len(), 64, "{id}");
        assert_eq!(id, format!("codex_{}_0xa64cd", "x".repeat(50)));
    }

    #[test]
    fn instances_merge_built_ins_accounts_and_explicit_entries() {
        let settings = json!({
            "providers": {
                "codex": { "enabled": true, "accounts": [{ "id": "work", "label": "Work", "homePath": "/h", "shadowHomePath": "" }] },
                "claudeAgent": { "enabled": false },
            },
            "providerInstances": {
                "claudeAgent": { "driver": "codex" },
                "codex_work": { "driver": "codex", "config": { "homePath": "/other" } },
                "my_claudeProfile": { "driver": "claudeAgent", "config": { "enabled": false } },
                "saint_unresolved_automation_x": { "driver": "codex" },
                "custom": { "driver": "unknown" },
            },
        });
        let instances = derive_provider_instances(&settings);
        let ids: Vec<&str> = instances.iter().map(|i| i.instance_id.as_str()).collect();
        assert_eq!(&ids[..2], ["codex", "claudeAgent"]);
        // A conflicting explicit entry removes the derived account route.
        assert!(!ids.contains(&"codex_work"));
        let claude = &instances[1];
        assert_eq!(
            (
                claude.display_name.as_str(),
                claude.enabled,
                claude.is_default
            ),
            ("Claude", false, true)
        );
        let profile = instances
            .iter()
            .find(|i| i.instance_id == "my_claudeProfile")
            .unwrap();
        assert_eq!(profile.display_name, "My Claude Profile");
        assert!(!profile.enabled);
        assert!(!ids.contains(&"custom"));
        assert!(!ids.contains(&"saint_unresolved_automation_x"));
        assert_eq!(
            instances
                .iter()
                .find(|i| i.instance_id == "opencode")
                .unwrap()
                .display_name,
            "OpenCode"
        );
    }
}
