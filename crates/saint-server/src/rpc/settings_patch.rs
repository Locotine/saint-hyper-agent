//! The input of `server.updateSettings`: TypeScript `ServerSettingsPatch` and
//! `applyServerSettingsPatch`. Unknown keys are dropped, and a value the web could not read back
//! is refused before anything is saved, because one such value would make every client reject
//! the whole settings object.

use serde_json::{json, Map, Value};

use super::server_and_provider::deep_merge;
use crate::agent_gateway::creation_input::{decode_saved_selection, js_trim, utf16_len};
use crate::provider_instances::{derive_provider_instances, PROVIDER_KINDS};
use crate::rpc_ws::RpcError;

enum Kind {
    Bool,
    /// Trimmed, at most this many UTF-16 units.
    Trimmed(usize),
    /// Kept as written, at most this many UTF-16 units.
    Raw(usize),
    /// Trimmed and not empty, at most this many UTF-16 units.
    Filled(usize),
    Slug,
    VariableName,
    OneOf(&'static [&'static str]),
    TextOrNull,
    Number,
    /// A number of at least this much.
    AtLeast(f64),
    CountOrNull,
    /// Settings of a provider's own, checked where they are used.
    Any,
    List(&'static Kind),
    Record(&'static Kind),
    Struct(&'static [Field]),
}

struct Field {
    key: &'static str,
    kind: Kind,
    absent: Absent,
}

/// What a missing key means.
enum Absent {
    Skipped,
    Refused,
    Text,
    No,
}

const fn field(key: &'static str, kind: Kind) -> Field {
    Field {
        key,
        kind,
        absent: Absent::Skipped,
    }
}

const fn needed(key: &'static str, kind: Kind, absent: Absent) -> Field {
    Field { key, kind, absent }
}

const SETTING: Kind = Kind::Trimmed(4096);
const NAMES: Kind = Kind::List(&Kind::Raw(256));

const PATCH: Kind = Kind::Struct(&[
    field("backgroundCompactionEnabled", Kind::Bool),
    field("idleCompactionEnabled", Kind::Bool),
    field("claudeUsageChecksEnabled", Kind::Bool),
    field("enableAssistantStreaming", Kind::Bool),
    field("enableProviderUpdateChecks", Kind::Bool),
    field("keepAwakeMode", Kind::OneOf(&["always", "agent", "off"])),
    field("lowerProviderProcessPriority", Kind::Bool),
    field("defaultThreadEnvMode", Kind::OneOf(&["local", "worktree"])),
    field("addProjectBaseDirectory", SETTING),
    field("githubInboxIncludeUpstreams", Kind::Bool),
    field("sidechatExpiry", Kind::OneOf(&["1h", "24h", "never"])),
    field(
        "sourceControlWritingStyle",
        Kind::OneOf(&["repository", "conventional", "custom"]),
    ),
    field("sourceControlCustomInstructions", Kind::Raw(4096)),
    field(
        "textGenerationModelSelection",
        Kind::Struct(&[
            field("provider", Kind::OneOf(&PROVIDER_KINDS)),
            field("instanceId", Kind::Slug),
            field("model", Kind::Raw(256)),
            field("options", Kind::Any),
        ]),
    ),
    field(
        "providers",
        Kind::Struct(&[
            field(
                "codex",
                Kind::Struct(&[
                    field("enabled", Kind::Bool),
                    field("binaryPath", SETTING),
                    field("customModels", NAMES),
                    field("homePath", SETTING),
                    field(
                        "accounts",
                        Kind::List(&Kind::Struct(&[
                            needed("id", Kind::Trimmed(64), Absent::Refused),
                            needed("label", SETTING, Absent::Text),
                            needed("homePath", SETTING, Absent::Text),
                            needed("shadowHomePath", SETTING, Absent::Text),
                        ])),
                    ),
                    field("selectedAccountId", Kind::Trimmed(64)),
                ]),
            ),
            field(
                "claudeAgent",
                Kind::Struct(&[
                    field("enabled", Kind::Bool),
                    field("binaryPath", SETTING),
                    field("customModels", NAMES),
                    field("homePath", SETTING),
                    field("launchArgs", Kind::Raw(4096)),
                    field("enableArtifacts", Kind::Bool),
                    field("confirmColdCacheResume", Kind::Bool),
                ]),
            ),
            field(
                "antigravity",
                Kind::Struct(&[
                    field("enabled", Kind::Bool),
                    field("binaryPath", SETTING),
                    field("customModels", NAMES),
                ]),
            ),
            field(
                "opencode",
                Kind::Struct(&[
                    field("enabled", Kind::Bool),
                    field("binaryPath", SETTING),
                    field("customModels", NAMES),
                    field("serverUrl", SETTING),
                    field("serverPassword", SETTING),
                    field("selfHostedUrl", SETTING),
                    field("selfHostedApiKey", SETTING),
                    field("experimentalWebSockets", Kind::Bool),
                ]),
            ),
        ]),
    ),
    field(
        "providerInstances",
        Kind::Record(&Kind::Struct(&[
            needed("driver", Kind::Slug, Absent::Refused),
            field("displayName", Kind::Filled(usize::MAX)),
            field("accentColor", Kind::Filled(usize::MAX)),
            field(
                "environment",
                Kind::List(&Kind::Struct(&[
                    needed("name", Kind::VariableName, Absent::Refused),
                    needed("value", Kind::Raw(usize::MAX), Absent::Text),
                    needed("sensitive", Kind::Bool, Absent::No),
                    field("valueRedacted", Kind::Bool),
                ])),
            ),
            field("enabled", Kind::Bool),
            field("config", Kind::Any),
        ])),
    ),
    field("skills", Kind::Struct(&[field("disabled", NAMES)])),
    field("onboardingCompletedAt", Kind::TextOrNull),
]);

/// The input of `economy.update`, TypeScript `EconomyUpdateInput`.
const ECONOMY: Kind = Kind::Struct(&[
    field("idleMinutes", Kind::AtLeast(1.0)),
    field("warnUsedPct", Kind::Number),
    field("criticalUsedPct", Kind::Number),
    field("seatCap", Kind::CountOrNull),
    field("hubShared", Kind::List(&Kind::Filled(usize::MAX))),
]);

/// Names the setting but never its value, which may be a secret.
fn invalid(path: &str) -> RpcError {
    let message = match path {
        "" => "Invalid settings: expected an object.".to_string(),
        path => format!("Invalid value for the setting {path}."),
    };
    RpcError::with_code(message, "INVALID_INPUT")
}

fn is_identifier(text: &str, max: usize, first: &str, rest: &str) -> bool {
    let is = |c: char, extra: &str| c.is_ascii_alphabetic() || extra.contains(c);
    text.len() <= max
        && text.chars().next().is_some_and(|c| is(c, first))
        && text.chars().all(|c| c.is_ascii_digit() || is(c, rest))
}

fn is_slug(text: &str) -> bool {
    is_identifier(text, 64, "", "_-")
}

fn decode(kind: &Kind, value: &Value, path: &str) -> Result<Value, RpcError> {
    let refused = || invalid(path);
    let text = |trim: bool, allowed: &dyn Fn(&str) -> bool| {
        value
            .as_str()
            .map(|text| if trim { js_trim(text) } else { text })
            .filter(|text| allowed(text))
            .map(|text| json!(text))
            .ok_or_else(refused)
    };
    let under = |key: &str| match path {
        "" => key.to_string(),
        path => format!("{path}.{key}"),
    };
    match kind {
        Kind::Any => Ok(value.clone()),
        Kind::Bool => value.as_bool().map(|b| json!(b)).ok_or_else(refused),
        Kind::Trimmed(max) => text(true, &|text| utf16_len(text) <= *max),
        Kind::Raw(max) => text(false, &|text| utf16_len(text) <= *max),
        Kind::Filled(max) => text(true, &|text| !text.is_empty() && utf16_len(text) <= *max),
        Kind::Slug => text(true, &is_slug),
        Kind::VariableName => text(true, &|text| is_identifier(text, 128, "_", "_")),
        Kind::OneOf(allowed) => text(false, &|text| allowed.contains(&text)),
        Kind::TextOrNull if value.is_null() => Ok(Value::Null),
        Kind::TextOrNull => text(false, &|_| true),
        Kind::Number if value.is_number() => Ok(value.clone()),
        Kind::AtLeast(min) if value.as_f64().is_some_and(|n| n >= *min) => Ok(value.clone()),
        Kind::CountOrNull if value.is_null() || value.is_u64() => Ok(value.clone()),
        Kind::Number | Kind::AtLeast(_) | Kind::CountOrNull => Err(refused()),
        Kind::List(item) => {
            let items = value.as_array().ok_or_else(refused)?;
            let decoded = items
                .iter()
                .enumerate()
                .map(|(index, value)| decode(item, value, &under(&index.to_string())));
            decoded.collect::<Result<Vec<_>, _>>().map(Value::Array)
        }
        Kind::Record(item) => {
            let mut out = Map::new();
            for (key, value) in value.as_object().ok_or_else(refused)? {
                let id = js_trim(key);
                if !is_slug(id) {
                    return Err(refused());
                }
                out.insert(id.to_string(), decode(item, value, &under(id))?);
            }
            Ok(Value::Object(out))
        }
        Kind::Struct(fields) => {
            let given = value.as_object().ok_or_else(refused)?;
            let mut out = Map::new();
            for Field { key, kind, absent } in *fields {
                let decoded = match (given.get(*key), absent) {
                    (Some(value), _) => decode(kind, value, &under(key))?,
                    (None, Absent::Skipped) => continue,
                    (None, Absent::Refused) => return Err(invalid(&under(key))),
                    (None, Absent::Text) => json!(""),
                    (None, Absent::No) => json!(false),
                };
                out.insert((*key).to_string(), decoded);
            }
            Ok(Value::Object(out))
        }
    }
}

/// The patch without the keys Saint does not know.
pub(super) fn decode_patch(payload: &Value) -> Result<Value, RpcError> {
    decode(&PATCH, payload, "")
}

/// The economy settings to change, without the keys Saint does not know.
pub(super) fn decode_economy(payload: &Value) -> Result<Value, RpcError> {
    decode(&ECONOMY, payload, "")
        .map_err(|error| RpcError::exception("EconomyError", error.message))
}

/// Removes the values of a settings file that no client could read, so the defaults take their
/// place. The writing model and the accounts are left to the rules for removed providers.
pub(super) fn drop_unreadable(settings: Option<&mut Value>) {
    fn check(fields: &[Field], settings: &mut Map<String, Value>, path: &str) {
        for Field { key, kind, .. } in fields {
            if matches!(*key, "textGenerationModelSelection" | "providerInstances") {
                continue;
            }
            let Some(value) = settings.get_mut(*key) else {
                continue;
            };
            let path = format!("{path}{key}");
            match (kind, value) {
                (Kind::Struct(fields), Value::Object(inner)) => {
                    check(fields, inner, &format!("{path}."));
                }
                (kind, value) => {
                    if decode(kind, value, &path).is_err() {
                        tracing::warn!(setting = %path, "Ignored a setting with an invalid value");
                        settings.remove(*key);
                    }
                }
            }
        }
    }
    let Some(Value::Object(settings)) = settings else {
        return;
    };
    if let Kind::Struct(fields) = &PATCH {
        check(fields, settings, "");
    }
    if let (Kind::Struct(fields), Some(Value::Object(economy))) =
        (&ECONOMY, settings.get_mut("economy"))
    {
        check(fields, economy, "economy.");
    }
}

/// Puts a decoded patch over the settings. `providerInstances` is replaced as a whole, so a
/// deleted account is gone, and so is the chosen writing model, so options of the previous
/// model do not stay with the next one.
pub(super) fn apply_patch(current: &mut Value, mut patch: Value) -> Result<(), RpcError> {
    let mut take = |key: &str| patch.as_object_mut().and_then(|patch| patch.remove(key));
    let instances = take("providerInstances");
    let selection = take("textGenerationModelSelection");
    deep_merge(current, patch);
    if let Some(instances) = instances {
        current["providerInstances"] = instances;
    }
    if let Some(selection) = selection {
        current["textGenerationModelSelection"] = select_model(current, &selection)?;
    }
    Ok(())
}

fn select_model(settings: &Value, patch: &Value) -> Result<Value, RpcError> {
    let saved = &settings["textGenerationModelSelection"];
    let id = patch["instanceId"]
        .as_str()
        .or(patch["provider"].as_str())
        .or(saved["instanceId"].as_str());
    let driver = id.and_then(|id| {
        let known = derive_provider_instances(settings);
        let found = known.into_iter().find(|known| known.instance_id == id);
        found.map(|known| known.driver)
    });
    let saved_provider = saved["provider"].as_str().unwrap_or("codex");
    let provider = driver
        .as_deref()
        .or(patch["provider"].as_str())
        .unwrap_or(saved_provider);
    let mut next = json!({ "provider": provider });
    if let Some(id) = id {
        next["instanceId"] = json!(id);
    }
    // Without a model, a new provider starts with its default one.
    if let Some(model) = patch.get("model") {
        next["model"] = model.clone();
    } else if provider == saved_provider {
        next["model"] = saved["model"].clone();
    }
    let replaces = ["provider", "instanceId", "model"]
        .iter()
        .any(|key| patch.get(*key).is_some());
    let kept = saved.get("options").filter(|_| !replaces);
    if let Some(options) = patch.get("options").or(kept) {
        next["options"] = options.clone();
    }
    decode_saved_selection(next).map_err(|_| invalid("textGenerationModelSelection"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(patch: Value) -> String {
        decode_patch(&patch).unwrap_err().message
    }

    #[test]
    fn unknown_keys_are_dropped_and_known_ones_cleaned() {
        let patch = decode_patch(&json!({
            "patch": { "keepAwakeMode": "off" },
            "addProjectBaseDirectory": "  /work ",
            "onboardingCompletedAt": null,
            "providers": {
                "grok": { "enabled": true },
                "opencode": { "serverPasswordConfigured": true, "serverUrl": "http://a" },
                "codex": { "accounts": [{ "id": "work", "extra": 1 }] },
            },
            "providerInstances": { "oc": {
                "driver": "opencode", "extra": 1, "config": { "anything": [1] },
                "environment": [{ "name": " KEY " }],
            } },
        }))
        .unwrap();
        assert_eq!(
            patch,
            json!({
                "addProjectBaseDirectory": "/work",
                "onboardingCompletedAt": null,
                "providers": {
                    "opencode": { "serverUrl": "http://a" },
                    "codex": { "accounts": [
                        { "id": "work", "label": "", "homePath": "", "shadowHomePath": "" }
                    ] },
                },
                "providerInstances": { "oc": {
                    "driver": "opencode", "config": { "anything": [1] },
                    "environment": [{ "name": "KEY", "value": "", "sensitive": false }],
                } },
            })
        );
    }

    #[test]
    fn a_value_no_client_could_read_is_refused_by_name_only() {
        let secret = refused(json!({ "providers": { "opencode": { "serverPassword": 90210 } } }));
        assert_eq!(
            secret,
            "Invalid value for the setting providers.opencode.serverPassword."
        );
        for patch in [
            json!([]),
            json!({ "keepAwakeMode": "banana" }),
            json!({ "enableAssistantStreaming": "yes" }),
            json!({ "enableAssistantStreaming": null }),
            json!({ "addProjectBaseDirectory": "x".repeat(4097) }),
            json!({ "providers": null }),
            json!({ "skills": { "disabled": [1] } }),
            json!({ "textGenerationModelSelection": { "provider": "grok" } }),
            json!({ "providerInstances": { "1x": { "driver": "codex" } } }),
            json!({ "providerInstances": { "x": { "enabled": true } } }),
            json!({ "providerInstances": { "x": { "driver": "codex", "displayName": " " } } }),
        ] {
            refused(patch);
        }
        for patch in [
            json!({ "idleMinutes": 0 }),
            json!({ "warnUsedPct": "80" }),
            json!({ "seatCap": 1.5 }),
            json!({ "hubShared": [" "] }),
        ] {
            assert!(decode_economy(&patch).is_err(), "{patch}");
        }
        let known = json!({ "seatCap": null, "idleMinutes": 2.5, "extra": 1 });
        assert_eq!(
            decode_economy(&known).unwrap(),
            json!({ "seatCap": null, "idleMinutes": 2.5 })
        );
    }

    #[test]
    fn a_settings_file_loses_only_its_unreadable_values() {
        let mut file = json!({
            "keepAwakeMode": "banana", "sidechatExpiry": "24h",
            "economy": { "warnUsedPct": 70, "seatCap": -1, "idleMinutes": 0 },
            "skills": null,
            "providers": { "codex": { "enabled": "no", "homePath": "/home" } },
        });
        drop_unreadable(Some(&mut file));
        assert_eq!(
            file,
            json!({
                "sidechatExpiry": "24h", "economy": { "warnUsedPct": 70 },
                "providers": { "codex": { "homePath": "/home" } },
            })
        );
    }

    #[test]
    fn a_new_writing_model_leaves_the_options_of_the_last_one_behind() {
        let saved = json!({
            "textGenerationModelSelection": {
                "provider": "codex", "instanceId": "codex", "model": "gpt-6-luna",
                "options": { "reasoningEffort": "high" },
            },
            "providerInstances": { "work": { "driver": "claudeAgent" } },
        });
        let select = |patch: Value| {
            let mut settings = saved.clone();
            let patch = json!({ "textGenerationModelSelection": patch });
            apply_patch(&mut settings, decode_patch(&patch)?)?;
            Ok::<_, RpcError>(settings["textGenerationModelSelection"].clone())
        };
        assert_eq!(
            select(json!({ "instanceId": "work", "model": "claude-sonnet-5" })).unwrap(),
            json!({ "provider": "claudeAgent", "instanceId": "work", "model": "claude-sonnet-5" })
        );
        assert_eq!(
            select(json!({ "provider": "opencode" })).unwrap(),
            json!({ "provider": "opencode", "instanceId": "opencode", "model": "openai/gpt-5" })
        );
        let options = json!({ "options": { "reasoningEffort": "low", "unknown": 1 } });
        assert_eq!(
            select(options).unwrap(),
            json!({
                "provider": "codex", "instanceId": "codex", "model": "gpt-6-luna",
                "options": { "reasoningEffort": "low" },
            })
        );
        assert!(select(json!({ "options": { "fastMode": "yes" } })).is_err());
    }
}
